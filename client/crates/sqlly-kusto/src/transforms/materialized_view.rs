//! Materialized views: an aggregation the cluster keeps up to date.
//!
//! <https://learn.microsoft.com/kusto/management/materialized-views/materialized-view-create>

use sqlly_lang::kql::lexer::TokenKind;

use super::{body, calls, code, incomplete, operators, with};
use crate::ingest_plan::commands::duration_literal;
use crate::text::{entity, string_literal};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MaterializedView {
    pub name: String,
    pub source: String,
    pub query: String,
    /// Start from the rows the table already has.
    pub backfill: bool,
    /// Backfill only rows loaded after this ISO time.
    pub effective_from: String,
    /// How late a duplicate or an update may arrive, such as `7d`.
    pub lookback: String,
    pub folder: String,
    pub doc: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewIssue {
    MissingName,
    MissingSource,
    Incomplete,
    NoSummarize,
    TwoSummarizes,
    SummarizeNotLast,
    /// `now()` and the like make the result depend on when it is computed.
    DependsOnTime(String),
    ForbiddenOperator(String),
    BadLookback,
    /// A lookback works only when every aggregation picks a row.
    LookbackNotAllowed,
    BadEffectiveDate,
    /// The date is read only when backfilling.
    DateWithoutBackfill,
    /// Allowed, and costs a full pass over the table.
    BackfillReadsAll,
}

impl ViewIssue {
    pub fn is_fatal(&self) -> bool {
        !matches!(self, Self::BackfillReadsAll | Self::DateWithoutBackfill)
    }
}

impl MaterializedView {
    pub fn issues(&self) -> Vec<ViewIssue> {
        let mut out = Vec::new();
        if self.name.trim().is_empty() {
            out.push(ViewIssue::MissingName);
        }
        if self.source.trim().is_empty() {
            out.push(ViewIssue::MissingSource);
        }
        if incomplete(&self.query) {
            out.push(ViewIssue::Incomplete);
        } else {
            let operators = operators(&self.query);
            match operators.iter().filter(|o| *o == "summarize").count() {
                0 => out.push(ViewIssue::NoSummarize),
                1 if operators.last().is_some_and(|o| o != "summarize") => {
                    out.push(ViewIssue::SummarizeNotLast);
                }
                1 => {}
                _ => out.push(ViewIssue::TwoSummarizes),
            }
            let forbidden = [
                "sort",
                "order",
                "top",
                "top-nested",
                "partition",
                "serialize",
            ];
            if let Some(operator) = operators.iter().find(|o| forbidden.contains(&o.as_str())) {
                out.push(ViewIssue::ForbiddenOperator(operator.clone()));
            }
            let clocks = ["now", "ago"];
            if let Some(function) = calls(&self.query, &clocks) {
                out.push(ViewIssue::DependsOnTime(function.to_string()));
            }
        }
        if !self.lookback.trim().is_empty() {
            if duration_literal(&self.lookback).is_none() {
                out.push(ViewIssue::BadLookback);
            } else if !incomplete(&self.query) && !picks_rows(&self.query) {
                out.push(ViewIssue::LookbackNotAllowed);
            }
        }
        let from = self.effective_from.trim();
        if !from.is_empty() {
            if effective(from).is_none() {
                out.push(ViewIssue::BadEffectiveDate);
            }
            if !self.backfill {
                out.push(ViewIssue::DateWithoutBackfill);
            }
        } else if self.backfill {
            out.push(ViewIssue::BackfillReadsAll);
        }
        out
    }

    pub fn command(&self) -> String {
        let mut properties = Vec::new();
        if self.backfill {
            properties.push("backfill=true".to_string());
            if let Some(from) = effective(self.effective_from.trim()) {
                properties.push(format!("effectiveDateTime=datetime({from})"));
            }
        }
        if let Some((lookback, _)) = duration_literal(&self.lookback) {
            properties.push(format!("lookback={lookback}"));
        }
        for (name, value) in [("folder", &self.folder), ("docString", &self.doc)] {
            if !value.trim().is_empty() {
                properties.push(format!("{name}={}", string_literal(value.trim())));
            }
        }
        // Backfilling is only accepted as an async command.
        format!(
            ".create {}materialized-view{} {} on table {}\n{{\n{}\n}}",
            if self.backfill { "async " } else { "" },
            with(&properties),
            entity(self.name.trim()),
            entity(self.source.trim()),
            body(&self.query)
        )
    }

    /// The aggregation over a few rows, to see its shape.
    pub fn test_query(&self, rows: u32) -> String {
        let source = entity(self.source.trim());
        format!(
            "let sqlly_rows = materialize({source} | take {rows});\nlet {source} = sqlly_rows;\n{}\n| take 50",
            body(&self.query)
        )
    }
}

/// Whether the `summarize` uses only `arg_max`, `arg_min` and `take_any` (or
/// their old names), the views a default lookback is documented for. True
/// without a `summarize`, which is reported by itself.
fn picks_rows(query: &str) -> bool {
    let tokens = code(query);
    let mut depth = 0usize;
    let mut called = None;
    let mut reading = false;
    for (at, (token, text)) in tokens.iter().enumerate() {
        let next = tokens.get(at + 1);
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
            }
            TokenKind::Pipe if depth == 0 => {
                reading = next.is_some_and(|(_, t)| t.eq_ignore_ascii_case("summarize"));
                if reading {
                    called = Some(Vec::new());
                }
            }
            TokenKind::Ident if depth == 0 && reading => {
                if *text == "by" {
                    reading = false;
                } else if next.is_some_and(|(t, _)| t.kind == TokenKind::LParen)
                    && let Some(called) = &mut called
                {
                    called.push(*text);
                }
            }
            _ => {}
        }
    }
    let picks = ["arg_max", "arg_min", "take_any", "argmax", "argmin", "any"];
    called.is_none_or(|called| {
        !called.is_empty() && called.iter().all(|function| picks.contains(function))
    })
}

/// `text` when it is an ISO date or time.
fn effective(text: &str) -> Option<String> {
    use crate::ingest_plan::values::convert;
    use crate::ingest_plan::{Raw, ScalarType};
    convert(&Raw::Text(text.to_string()), ScalarType::DateTime, false)
        .ok()?
        .text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(query: &str) -> MaterializedView {
        MaterializedView {
            name: "Latest".into(),
            source: "T".into(),
            query: query.into(),
            ..MaterializedView::default()
        }
    }

    #[test]
    fn the_documented_rules_are_checked() {
        let good = "T | where a > 1 | summarize arg_max(at, *) by id";
        assert_eq!(view(good).issues(), []);
        for (query, issue) in [
            ("T | where a > 1", ViewIssue::NoSummarize),
            (
                "T | summarize count() by a | where a > 1",
                ViewIssue::SummarizeNotLast,
            ),
            (
                "T | summarize count() by a, b | summarize count() by a",
                ViewIssue::TwoSummarizes,
            ),
            (
                "T | where at > ago(1d) | summarize count() by a",
                ViewIssue::DependsOnTime("ago".into()),
            ),
            (
                "T | sort by a | summarize count() by a",
                ViewIssue::ForbiddenOperator("sort".into()),
            ),
        ] {
            assert_eq!(view(query).issues(), [issue], "{query}");
        }
    }

    #[test]
    fn a_lookback_needs_a_view_that_picks_rows() {
        for (query, allowed) in [
            ("T | summarize arg_max(at, *) by id", true),
            (
                "T | summarize hint.strategy=shuffle Last = arg_min(at, *) by bin(at, 1d)",
                true,
            ),
            (
                "T | where max(a, b) > 1 | summarize take_any(*) by id",
                true,
            ),
            ("T | summarize count() by id", false),
            ("T | summarize arg_max(at, *), count() by id", false),
            ("T | summarize by id", false),
        ] {
            let mut view = view(query);
            assert_eq!(view.issues(), [], "{query}");
            view.lookback = "7d".into();
            let refused = view.issues() == [ViewIssue::LookbackNotAllowed];
            assert_eq!(refused, !allowed, "{query}: {:?}", view.issues());
        }
        assert!(ViewIssue::LookbackNotAllowed.is_fatal());
    }

    #[test]
    fn backfill_is_async_and_warned_about() {
        let mut view = view("T | summarize arg_max(at, *) by a");
        assert!(
            view.command()
                .starts_with(".create materialized-view ['Latest'] on table ['T']")
        );
        view.backfill = true;
        view.lookback = "7d".into();
        assert_eq!(view.issues(), [ViewIssue::BackfillReadsAll]);
        assert!(!view.issues()[0].is_fatal());
        view.effective_from = "2026-01-01".into();
        assert_eq!(view.issues(), []);
        assert!(view.command().starts_with(
            ".create async materialized-view with (backfill=true, effectiveDateTime=datetime(2026-01-01T00:00:00.0000000Z), lookback=7d) ['Latest']"
        ));
        view.lookback = "7 days) x".into();
        view.effective_from = "yesterday".into();
        assert_eq!(
            view.issues(),
            [ViewIssue::BadLookback, ViewIssue::BadEffectiveDate]
        );
        assert!(!view.command().contains("days"));
    }
}
