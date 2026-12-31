//! The shared model of a KQL script that completion, hover, signature help
//! and the lint all read: where statements and pipeline stages begin (from
//! `sqlly_lang::kql`'s lexer and `parse_script`), which columns flow into
//! each stage (schema propagated stage by stage from the source table), and
//! what the caret's position inside a stage asks for.
//!
//! Propagation is deliberately forgiving: an operator it does not model keeps
//! the previous columns and marks the scope inexact, so completion degrades
//! to "probably these columns" instead of going empty, and the lint stays
//! quiet about columns it cannot be sure of.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use sqlly_lang::kql::lexer::{Token, TokenKind};
use sqlly_lang::kql::pipeline::StatementKind;
use sqlly_lang::kql::queries::{query_breaks, script_tokens};

use super::schema::{KqlSchema, KqlType};
use super::vocabulary::{
    BAG_EXPANSION_KINDS, JOIN_KINDS, KeywordDoc, KqlVocabulary, LOOKUP_KINDS, PARSE_KINDS, PLUGINS,
    RENDER_CHARTS, RENDER_KINDS, RENDER_PROPERTIES, UNION_KINDS, WORD_OPERATORS, vocabulary,
};

/// How deep nested pipelines (`join (…)`, `let f = () { … }`) are followed.
const MAX_NESTING: usize = 8;

mod caret;
mod lets;
mod parse;
mod propagate;
mod scope;
mod script;
mod slots;
mod types;

pub use caret::*;
pub use lets::*;
pub use parse::*;
pub use propagate::*;
pub use scope::*;
pub use script::*;
use slots::*;
pub use types::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kql::schema::{KqlColumn, KqlTable};

    pub(crate) fn schema() -> KqlSchema {
        KqlSchema::new(
            "Samples",
            vec![
                KqlTable::new(
                    "StormEvents",
                    vec![
                        KqlColumn::new("StartTime", KqlType::DateTime),
                        KqlColumn::new("State", KqlType::String),
                        KqlColumn::new("EventType", KqlType::String),
                        KqlColumn::new("DamageProperty", KqlType::Long),
                        KqlColumn::new("StormSummary", KqlType::Dynamic),
                    ],
                ),
                KqlTable::new(
                    "PopulationData",
                    vec![
                        KqlColumn::new("State", KqlType::String),
                        KqlColumn::new("Population", KqlType::Long),
                    ],
                ),
            ],
        )
    }

    fn out_columns(text: &str) -> Vec<(String, KqlType)> {
        let schema = schema();
        let all = all_pipelines(text, &schema);
        let last = all.pipelines.last().unwrap();
        last.scopes
            .last()
            .unwrap()
            .columns
            .iter()
            .map(|c| (c.name.clone(), c.ty))
            .collect()
    }

    fn names(text: &str) -> Vec<String> {
        out_columns(text).into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn project_family() {
        assert_eq!(
            names("StormEvents | project State, Dmg = DamageProperty * 2"),
            ["State", "Dmg"]
        );
        assert_eq!(
            names("StormEvents | project-away State, Storm*"),
            ["StartTime", "EventType", "DamageProperty"]
        );
        assert_eq!(
            names("StormEvents | project-keep Event*, State"),
            ["State", "EventType"]
        );
        assert_eq!(
            names(
                "StormEvents | project-rename Kind = EventType | project-away StartTime, DamageProperty, StormSummary"
            ),
            ["State", "Kind"]
        );
        let cols = out_columns(
            "StormEvents | extend Len = strlen(State), Day = startofday(StartTime), Big = DamageProperty > 5",
        );
        assert!(cols.contains(&("Len".into(), KqlType::Long)));
        assert!(cols.contains(&("Day".into(), KqlType::DateTime)));
        assert!(cols.contains(&("Big".into(), KqlType::Bool)));
    }

    #[test]
    fn summarize_names_and_types() {
        let cols = out_columns(
            "StormEvents | summarize count(), dcount(State), Total = sum(DamageProperty), make_set(EventType), percentiles(DamageProperty, 50, 95) by bin(StartTime, 1d), EventType",
        );
        let names: Vec<_> = cols.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            names,
            [
                "StartTime",
                "EventType",
                "count_",
                "dcount_State",
                "Total",
                "set_EventType",
                "percentile_DamageProperty_50",
                "percentile_DamageProperty_95"
            ]
        );
        assert_eq!(cols[0].1, KqlType::DateTime);
        assert_eq!(cols[2].1, KqlType::Long);
        assert_eq!(cols[5].1, KqlType::Dynamic);
        assert_eq!(names_of("StormEvents | count"), ["Count"]);
        assert_eq!(
            names_of("StormEvents | summarize arg_max(StartTime, *) by State"),
            [
                "State",
                "StartTime",
                "EventType",
                "DamageProperty",
                "StormSummary"
            ]
        );
    }

    fn names_of(text: &str) -> Vec<String> {
        names(text)
    }

    #[test]
    fn joins_unions_and_expansions() {
        assert_eq!(
            names(
                "StormEvents | project State, EventType | join kind=inner (PopulationData) on State"
            ),
            ["State", "EventType", "State1", "Population"]
        );
        assert_eq!(
            names("StormEvents | project State | join kind=leftanti PopulationData on State"),
            ["State"]
        );
        assert_eq!(
            names("StormEvents | project State | lookup PopulationData on State"),
            ["State", "Population"]
        );
        assert_eq!(
            names(
                "union withsource=Src StormEvents, PopulationData | project-away StartTime, EventType, DamageProperty, StormSummary"
            ),
            ["Src", "State", "Population"]
        );
        let cols = out_columns(
            "StormEvents | project StormSummary | mv-expand with_itemindex=Idx StormSummary to typeof(string)",
        );
        assert_eq!(
            cols,
            [
                ("StormSummary".into(), KqlType::String),
                ("Idx".into(), KqlType::Long)
            ]
        );
        assert_eq!(
            names("StormEvents | project EventType | parse EventType with Kind \" \" Rest:long"),
            ["EventType", "Kind", "Rest"]
        );
        let cols = out_columns(
            "StormEvents | make-series n = count() default = 0 on StartTime step 1d by State",
        );
        assert_eq!(
            cols.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
            ["State", "n", "StartTime"]
        );
    }

    #[test]
    fn unknown_operators_keep_columns_inexactly() {
        let schema = schema();
        let all = all_pipelines(
            "StormEvents | evaluate bag_unpack(StormSummary) | where State == 'x'",
            &schema,
        );
        let last = all.pipelines[0].scopes.last().unwrap();
        assert!(!last.exact);
        assert!(last.column("State").is_some());
        let all = all_pipelines("Nope | take 1", &schema);
        assert!(!all.pipelines[0].scopes.last().unwrap().exact);
    }

    #[test]
    fn lets_bind_tabular_and_scalar_names() {
        let text = "let big = StormEvents | where DamageProperty > 1000 | project State, DamageProperty;\nlet n = 5;\nbig | take n";
        assert_eq!(names(text), ["State", "DamageProperty"]);
        let schema = schema();
        let ctx = cursor_context(text, text.len(), &schema);
        assert!(
            ctx.lets
                .iter()
                .any(|(n, b)| n == "n" && *b == LetBinding::Scalar(KqlType::Long))
        );
    }

    #[test]
    fn a_let_ends_with_its_query() {
        let text = "let big = StormEvents | project State;\nbig | take 1\n\nbig | take 2";
        let schema = schema();
        let all = all_pipelines(text, &schema);
        assert!(all.pipelines[1].scopes.last().unwrap().exact);
        assert!(!all.pipelines[2].scopes.last().unwrap().exact);
        assert!(all.lets.contains_key("big"));
        assert_eq!(all.query_lets.len(), 2);
        assert!(all.query_lets[1].is_empty());
        let names = |at: usize| cursor_context(text, at, &schema).lets.len();
        assert_eq!(names(text.find("\n\n").unwrap()), 1);
        assert_eq!(names(text.len()), 0);
    }

    #[test]
    fn columns_with_a_name_only_the_service_knows_leave_the_scope_open() {
        let schema = schema();
        let out = |text: &str| {
            all_pipelines(text, &schema).pipelines[0]
                .scopes
                .last()
                .unwrap()
                .clone()
        };
        for open in [
            "StormEvents | project tostring(StormSummary.a)",
            "StormEvents | extend strlen(State)",
            "StormEvents | distinct tostring(StormSummary.a)",
            "StormEvents | summarize count() by tostring(StormSummary.a)",
            "StormEvents | summarize sum(DamageProperty) / count()",
            "StormEvents | summarize dcount(tostring(StormSummary.a))",
            "StormEvents | summarize (a, b) = arg_max(StartTime, State)",
            "StormEvents | summarize a = arg_max(StartTime, State)",
            "StormEvents | extend (a, b) = f(State)",
            "StormEvents | mv-expand StormSummary.items",
            "union (StormEvents | project a = 1), (StormEvents | project a = 'x')",
        ] {
            assert!(!out(open).exact, "{open}");
        }
        for known in [
            "StormEvents | project DamageProperty * 2",
            "StormEvents | summarize a = max(StartTime), count(), dcount(State) by bin(StartTime, 1d)",
            "StormEvents | summarize a = arg_max(StartTime) by State",
            "union (StormEvents | project a = 1), (StormEvents | project a = 2)",
        ] {
            assert!(out(known).exact, "{known}");
        }
        assert!(
            out("StormEvents | extend (a, b) = f(State)")
                .column("b")
                .is_some()
        );
    }

    #[test]
    fn source_forms() {
        assert_eq!(names("range x from 1 to 10 step 1"), ["x"]);
        assert_eq!(names("print a = 1, strlen('x')"), ["a", "print_0"]);
        assert_eq!(
            out_columns("datatable (Name:string, N:long) ['a', 1]"),
            [
                ("Name".into(), KqlType::String),
                ("N".into(), KqlType::Long)
            ]
        );
        let schema = schema();
        let all = all_pipelines(
            "cluster('help').database('Samples').StormEvents | take 1",
            &schema,
        );
        let s = all.pipelines[0].scopes.last().unwrap();
        assert!(s.column("State").is_some());
        assert_eq!(
            s.source_expr.as_deref(),
            Some("cluster('help').database('Samples').StormEvents")
        );
    }

    #[test]
    fn cache_returns_the_same_parse_for_the_same_text() {
        let a = parsed("T | take 1");
        let b = parsed("T | take 1");
        assert!(Rc::ptr_eq(&a, &b));
        let c = parsed("T | take 2");
        assert!(!Rc::ptr_eq(&a, &c));
    }

    #[test]
    fn unquote_handles_every_string_form() {
        assert_eq!(unquote(r#""a\"b""#), "a\"b");
        assert_eq!(unquote(r#"@"C:\x""y""#), "C:\\x\"y");
        assert_eq!(unquote("h'secret'"), "secret");
        assert_eq!(unquote("'it\\'s'"), "it's");
    }
}
