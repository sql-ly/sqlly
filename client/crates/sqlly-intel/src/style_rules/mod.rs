//! A team's SQL style: one file in a repository that sets how SQL is laid
//! out and which rules it must follow.
//!
//! The editor and `sqlly lint` run the same code: [`discover::find`] locates
//! the file, [`StyleFile::parse`] reads it, [`lint`] checks a script and
//! [`fix`] applies the edits that cannot change what a statement returns.
//! Layout is the formatter's work ([`check_format`]).
//!
//! The rules read tokens, not a grammar, so a script no parser fully models
//! is still checked. What cannot be read (template code, a routine body in a
//! string, broken text) is listed in [`LintReport::not_checked`], and rules
//! that need a schema are listed in [`LintReport::skipped`] when there is
//! none. One pass is linear in the size of the script.

mod blocks;
mod config;
#[cfg(not(target_arch = "wasm32"))]
pub mod discover;
mod fix;
pub mod output;
mod rule;
mod rules;
mod schema;
mod script;
pub mod sqlfluff;
mod suppress;
#[cfg(test)]
mod tests;
mod yaml;

pub use config::{
    Case, Effective, FILE_NAME, FILE_NAMES, Naming, NotEqual, RuleSet, StyleError, StyleFile,
    StyleProblem, glob_match, set_rule_level, starter,
};
pub use fix::{Fixed, FormatCheck, apply_edits, check_format, fix, format_ignored};
pub use rule::{FixKind, Rule, Severity};
pub use rules::lint;
pub use schema::LintSchema;

use sqlly_lang::sqlformat::SqlDialect;

/// What to check a script with.
#[derive(Clone, Copy)]
pub struct LintInput<'a> {
    pub text: &'a str,
    /// `AutoDetect` reads the engine from the text.
    pub dialect: SqlDialect,
    pub rules: &'a RuleSet,
    /// The tables and columns the script runs against, when known.
    pub schema: Option<&'a LintSchema>,
}

/// Replace the bytes `start..end` with `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    /// The edits cannot change what the statement returns. Anything else is
    /// a suggestion, applied only when a person picks it.
    pub safe: bool,
    pub edits: Vec<Edit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: Rule,
    pub severity: Severity,
    pub start: usize,
    pub end: usize,
    /// Names from the script or schema that make the finding concrete. May
    /// be empty; never prose.
    pub detail: String,
    pub fix: Option<Fix>,
}

impl Finding {
    /// The finding in English, for the command line.
    pub fn message(&self) -> String {
        if self.detail.is_empty() {
            self.rule.summary().to_string()
        } else {
            format!("{} ({})", self.rule.summary(), self.detail)
        }
    }
}

/// Why a part of a script was not checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotCheckedReason {
    /// A template expression whose text is only known when it is rendered.
    TemplateExpression,
    /// A query with template branches or loops inside it: only the rules
    /// that look at single words ran on it.
    TemplateBranches,
    /// A routine body written as a string.
    RoutineBody,
    /// Text that does not read as SQL, such as a string that never ends.
    Unreadable,
    /// The script is larger than the formatter and linter take.
    TooLarge,
}

impl NotCheckedReason {
    pub fn id(self) -> &'static str {
        match self {
            Self::TemplateExpression => "template-expression",
            Self::TemplateBranches => "template-branches",
            Self::RoutineBody => "routine-body",
            Self::Unreadable => "unreadable",
            Self::TooLarge => "too-large",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::TemplateExpression => "template expression, known only when it is rendered",
            Self::TemplateBranches => {
                "query with template branches inside, checked word by word only"
            }
            Self::RoutineBody => "routine body written as a string",
            Self::Unreadable => "text that does not read as SQL",
            Self::TooLarge => "script larger than the 10 MB limit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotChecked {
    pub start: usize,
    pub end: usize,
    pub reason: NotCheckedReason,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LintReport {
    /// In the order they stand in the script.
    pub findings: Vec<Finding>,
    pub not_checked: Vec<NotChecked>,
    /// Rules that are switched on but had no schema to check against.
    pub skipped: Vec<Rule>,
    /// Findings an inline comment switched off.
    pub suppressed: usize,
}

/// Line starts of a text, for turning offsets into lines and columns.
pub struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
    /// The last answer of `line_column` (line, offset, characters before
    /// it), so findings on one very long line are not each counted from its
    /// start.
    last: std::cell::Cell<(usize, usize, usize)>,
}

impl<'a> Lines<'a> {
    pub fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(
            text.bytes()
                .enumerate()
                .filter(|(_, b)| *b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Self {
            text,
            starts,
            last: std::cell::Cell::new((0, 0, 0)),
        }
    }

    /// 0-based line of byte `offset`.
    pub fn line(&self, offset: usize) -> usize {
        self.starts.partition_point(|&s| s <= offset) - 1
    }

    /// 1-based line and column, the column counted in characters.
    pub fn line_column(&self, offset: usize) -> (usize, usize) {
        let line = self.line(offset);
        let offset = offset.min(self.text.len());
        let (last_line, at, count) = self.last.get();
        let (from, counted) = if last_line == line && at <= offset {
            (at, count)
        } else {
            (self.starts[line], 0)
        };
        let Some(between) = self.text.get(from..offset) else {
            return (line + 1, 1);
        };
        let chars = counted + between.chars().count();
        self.last.set((line, offset, chars));
        (line + 1, chars + 1)
    }

    /// The text of 0-based `line`, without its line break.
    pub fn text_of(&self, line: usize) -> &'a str {
        let Some(&start) = self.starts.get(line) else {
            return "";
        };
        let end = self
            .starts
            .get(line + 1)
            .map_or(self.text.len(), |next| next - 1);
        self.text[start..end].trim_end_matches('\r')
    }
}
