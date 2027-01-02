//! Applies fixes and compares a script with its formatted form.

use sqlly_lang::sqlformat::{
    FormatDecline, SqlDialect, SqlFormattingPreferences, describe_decline,
    format_sql_report_catching,
};

use super::rule::Rule;
use super::rules::lint;
use super::script::{Script, Tok};
use super::suppress::Suppressions;
use super::{Edit, Lines, LintInput};

/// One fix can uncover the next (a table alias, then its column); more
/// rounds than this would mean two rules undo each other.
const MAX_ROUNDS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixed {
    pub text: String,
    /// How many findings were fixed.
    pub count: usize,
}

/// `input.text` with every safe fix applied. The result is compared with the
/// original token by token: if anything but the allowed words changed, the
/// original comes back untouched.
pub fn fix(input: LintInput<'_>) -> Fixed {
    let mut text = input.text.to_string();
    let mut count = 0;
    for _ in 0..MAX_ROUNDS {
        let report = lint(LintInput {
            text: &text,
            ..input
        });
        let mut edits = Vec::new();
        let mut used = 0;
        let mut reach = 0;
        for finding in &report.findings {
            let Some(fix) = finding.fix.as_ref().filter(|f| f.safe) else {
                continue;
            };
            // Findings come in order, so a fix that starts before the last
            // one ended overlaps it and waits for the next round.
            if fix.edits.iter().any(|e| e.start < reach) {
                continue;
            }
            reach = fix.edits.iter().map(|e| e.end).max().unwrap_or(reach);
            edits.extend(fix.edits.iter().cloned());
            used += 1;
        }
        if edits.is_empty() {
            break;
        }
        let next = apply_edits(&text, edits);
        if !same_meaning(&text, &next, input) {
            break;
        }
        text = next;
        count += used;
    }
    Fixed { text, count }
}

/// `text` with `edits`, which must not overlap, applied.
pub fn apply_edits(text: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by_key(|e| (e.start, e.end));
    let mut out = String::with_capacity(text.len() + edits.len() * 4);
    let mut at = 0;
    for edit in &edits {
        let (Some(before), true) = (text.get(at..edit.start), edit.end >= edit.start) else {
            continue;
        };
        out.push_str(before);
        out.push_str(&edit.text);
        at = edit.end;
    }
    out.push_str(text.get(at..).unwrap_or(""));
    out
}

/// Whether `after` is `before` with nothing but AS and INNER added and
/// not-equal operators swapped.
fn same_meaning(before: &str, after: &str, input: LintInput<'_>) -> bool {
    let old = Script::read(before, input.dialect);
    // Pin the engine: the edits must not change how the text is read.
    let new = Script::read(after, old.sql);
    if old.has_errors
        || new.has_errors
        || old.comments.len() != new.comments.len()
        || old
            .comments
            .iter()
            .zip(&new.comments)
            .any(|(a, b)| a.text != b.text)
    {
        return false;
    }
    let not_equal = |t: &Tok<'_>| matches!(t.text, "<>" | "!=");
    let mut left = old.toks.iter().peekable();
    for tok in &new.toks {
        let next = left.peek().copied();
        match next {
            Some(t) if t.text == tok.text || (not_equal(t) && not_equal(tok)) => {
                left.next();
            }
            _ if tok.is_word("AS") && !next.is_some_and(|t| old.may_start_statement(t)) => {}
            _ if tok.is_word("INNER") => {}
            _ => return false,
        }
    }
    left.next().is_none()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatCheck {
    Same,
    /// The script in the team's layout.
    Differs(String),
    /// The formatter left it alone; the reason, in English.
    Declined(String),
    /// A comment in the script asks for it.
    Ignored,
}

/// Whether a comment in `text` leaves the whole file out of the layout.
pub fn format_ignored(text: &str, dialect: SqlDialect) -> bool {
    text.contains("lint:ignore-file")
        && Suppressions::read(text, &Script::read(text, dialect), &Lines::new(text))
            .covers_file(Rule::Format)
}

/// Compares `text` with its formatted form.
pub fn check_format(text: &str, prefs: &SqlFormattingPreferences) -> FormatCheck {
    if format_ignored(text, prefs.dialect) {
        return FormatCheck::Ignored;
    }
    let once = match format(text, prefs) {
        Ok(out) => out,
        Err(None) => return FormatCheck::Same,
        Err(Some(why)) => return FormatCheck::Declined(why),
    };
    if once == text {
        return FormatCheck::Same;
    }
    // Formatting the result again must not move it, or a file this wrote
    // would fail its own check.
    match format(&once, prefs) {
        Ok(twice) if twice == text => FormatCheck::Same,
        Ok(twice) => FormatCheck::Differs(twice),
        Err(_) => FormatCheck::Differs(once),
    }
}

/// `Err(None)` when there is nothing to lay out.
fn format(text: &str, prefs: &SqlFormattingPreferences) -> Result<String, Option<String>> {
    let report = format_sql_report_catching(text, prefs, None);
    match report.declined {
        Some(FormatDecline::Empty) => return Err(None),
        Some(decline) => return Err(Some(describe_decline(text, &decline))),
        None => {}
    }
    let mut out = report.output;
    // The formatter works on a script, not a file: keep the file's last
    // line break as it was.
    let kept = &text[text.trim_end_matches(['\n', '\r']).len()..];
    let ending = if kept.starts_with("\r\n") {
        "\r\n"
    } else if kept.is_empty() {
        ""
    } else {
        "\n"
    };
    out.truncate(out.trim_end_matches(['\n', '\r']).len());
    out.push_str(ending);
    Ok(out)
}
