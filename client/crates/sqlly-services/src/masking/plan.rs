//! Stored values in execution plans.
//!
//! A plan can say more than its statement did: a constant the server looked up
//! (MySQL reads a one-row table while it plans), the filter of a view or of a
//! row policy, the values a parameter had.

use super::{MASKED, MaskingRules, Names, contains_term, identifiers, mentions_masked_column};
use serde_json::Value;
use sqlly_core::MaskingOverrides;
use sqlly_intel::plans::{ExecutionPlan, PlanDialect};

/// Whether a plan names a masked column, which its statement need not do: a
/// view can read one. `doc` is the document that `plans` were read from, which
/// can say more than they keep.
pub fn plan_names_masked_column(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    plans: &[ExecutionPlan],
    doc: &str,
) -> bool {
    if !rules.enabled {
        return false;
    }
    let mut words = std::collections::BTreeSet::new();
    let bare = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty() && !word.starts_with(|c: char| c.is_ascii_digit()))
            .map(str::to_string)
            .collect()
    };
    words.extend(bare(doc));
    for plan in plans {
        let Ok(mut plan) = serde_json::to_value(plan) else {
            return true;
        };
        each_text(&mut plan, &mut |text: &mut String| {
            words.extend(bare(text));
            // A quoted name may have spaces.
            words.extend(identifiers(text));
        });
    }
    let words: Vec<String> = words.into_iter().collect();
    mentions_masked_column(Names::Other, rules, overrides, &words)
}

/// `plan` without the strings and numbers in its texts that `sql` does not say
/// itself. Row counts and costs stay. `None` when they cannot be told apart.
pub fn plan_without_values(sql: &str, plan: &ExecutionPlan) -> Option<ExecutionPlan> {
    // These print strings without quotes: `EqualTo(email,ann@x.org)`.
    if matches!(
        plan.dialect,
        Some(PlanDialect::Databricks | PlanDialect::BigQuery)
    ) {
        return None;
    }
    let known = sql.to_lowercase();
    let dialect = plan.dialect;
    let mut plan = serde_json::to_value(plan).ok()?;
    each_text(&mut plan, &mut |text: &mut String| {
        *text = without_literals(&known, dialect, text)
    });
    serde_json::from_value(plan).ok()
}

fn each_text(value: &mut Value, change: &mut impl FnMut(&mut String)) {
    match value {
        Value::String(text) => change(text),
        Value::Array(items) => items.iter_mut().for_each(|item| each_text(item, change)),
        Value::Object(fields) => fields.values_mut().for_each(|own| each_text(own, change)),
        _ => {}
    }
}

/// `text` with each string, number, `true` and `false` replaced that `known`,
/// in lower case, does not have.
fn without_literals(known: &str, dialect: Option<PlanDialect>, text: &str) -> String {
    let says = |value: &str| contains_term(known, &value.to_lowercase());
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    // How the engine closes a name it quotes, where that is not with `"`.
    let name_end = |c: char| match (c, dialect) {
        ('`', Some(PlanDialect::MySql | PlanDialect::MariaDb | PlanDialect::ClickHouse)) => {
            Some('`')
        }
        ('[', Some(PlanDialect::SqlServer)) => Some(']'),
        _ => None,
    };
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some(close) = name_end(c) {
            // A quote in a name opens no string. ClickHouse can escape the
            // closing one, so a name with a backslash may go on to the end.
            let end = closing_quote(&rest[1..], close)
                .filter(|end| close == ']' || !rest[1..=*end].contains('\\'));
            let Some(end) = end else {
                out.push(c);
                out.push_str(MASKED);
                return out;
            };
            out.push_str(&rest[..end + 2]);
            rest = &rest[end + 2..];
        } else if matches!(c, '\'' | '"') {
            let body = &rest[1..];
            // Engines disagree on what a backslash does to a quote, so with
            // one the string may go on to the end.
            let end = if body.contains('\\') {
                None
            } else {
                closing_quote(body, c)
            };
            let value = &body[..end.unwrap_or(body.len())];
            out.push(c);
            out.push_str(if value.is_empty() || says(value) {
                value
            } else {
                MASKED
            });
            let Some(end) = end else {
                return out;
            };
            out.push(c);
            rest = &body[end + 1..];
        } else if is_word(c) {
            let is_number = c.is_ascii_digit();
            let end = rest
                .find(|c: char| !is_word(c) && !(is_number && c == '.'))
                .unwrap_or(rest.len());
            let word = &rest[..end];
            // `@1` and `$1` are parameters.
            let is_parameter = out.ends_with(['@', '$'])
                && word.len() < 4
                && word.chars().all(|c| c.is_ascii_digit());
            let is_truth = ["true", "false"]
                .iter()
                .any(|own| word.eq_ignore_ascii_case(own));
            if (is_truth || c.is_numeric() && !is_parameter) && !says(word) {
                // Quoted, so that what reads the text next sees a value.
                out.push('\'');
                out.push_str(MASKED);
                out.push('\'');
            } else {
                out.push_str(word);
            }
            rest = &rest[end..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// Where the string `body` starts with ends. A doubled quote is part of it.
fn closing_quote(body: &str, quote: char) -> Option<usize> {
    let mut from = 0;
    loop {
        let at = from + body[from..].find(quote)?;
        if !body[at + 1..].starts_with(quote) {
            return Some(at);
        }
        from = at + 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::plans::{PlanNode, PlanParameter};

    #[test]
    fn a_plan_keeps_only_the_values_its_statement_says() {
        let sql = "SELECT id FROM users WHERE city = 'Oslo' AND age > 30";
        let dialect = Some(PlanDialect::SqlServer);
        let clean = |text: &str| without_literals(&sql.to_lowercase(), dialect, text);
        for (text, shown) in [
            (
                "((city = 'Oslo'::text) AND (age > 30))",
                "((city = 'Oslo'::text) AND (age > 30))",
            ),
            ("(ssn = 'Ann''s'::text)", "(ssn = '[masked]'::text)"),
            ("(ssn = 123456789)", "(ssn = '[masked]')"),
            (
                "[ssn]=N'x-1' AND [idx_2]=(-4.50)",
                "[ssn]=N'[masked]' AND [idx_2]=(-'[masked]')",
            ),
            // Cut short, or with a backslash that some engines read.
            ("(ssn = 'ann@x", "(ssn = '[masked]"),
            (r"(ssn = 'O\'Hara' and y = 'z')", "(ssn = '[masked]"),
            ("[a]=[@1] AND b = $2", "[a]=[@1] AND b = $2"),
            ("Index Scan using users_pk2", "Index Scan using users_pk2"),
        ] {
            assert_eq!(clean(text), shown, "{text}");
        }
    }

    #[test]
    fn a_quote_in_a_name_opens_no_string() {
        for (dialect, text, shown) in [
            (
                PlanDialect::SqlServer,
                "[it's]=N'ann' AND [a]]'b]='bob'",
                "[it's]=N'[masked]' AND [a]]'b]='[masked]'",
            ),
            (
                PlanDialect::MySql,
                "(`t`.`it's` = 'ann') and (`a``'b` = 'bob')",
                "(`t`.`it's` = '[masked]') and (`a``'b` = '[masked]')",
            ),
            (
                PlanDialect::ClickHouse,
                "equals(`it's`, 'ann')",
                "equals(`it's`, '[masked]')",
            ),
            // Cut short, or with a backslash before the end.
            (
                PlanDialect::SqlServer,
                "[a]='x' [it's 'ann",
                "[a]='[masked]' [[masked]",
            ),
            (PlanDialect::MariaDb, "`it's 'ann'", "`[masked]"),
            (PlanDialect::ClickHouse, r"`a\`'b` = 'ann'", "`[masked]"),
        ] {
            assert_eq!(without_literals("", Some(dialect), text), shown, "{text}");
        }
    }

    #[test]
    fn a_truth_value_is_hidden_unless_the_statement_says_it() {
        let clean = |known: &str| {
            let text = "(is_vip = TRUE) AND (truest = 'x')";
            without_literals(known, Some(PlanDialect::Postgres), text)
        };
        assert_eq!(
            clean("select 1"),
            "(is_vip = '[masked]') AND (truest = '[masked]')"
        );
        assert_eq!(
            clean("where is_vip = true"),
            "(is_vip = TRUE) AND (truest = '[masked]')"
        );
    }

    #[test]
    fn the_whole_document_is_searched_for_a_masked_column() {
        let rules = MaskingRules::default();
        let own = crate::masking::trace_tests::email_masked();
        let named =
            |plans: &[ExecutionPlan], doc: &str| plan_names_masked_column(&rules, &own, plans, doc);
        let plan = ExecutionPlan {
            nodes: vec![PlanNode {
                filter: Some("(email = 'x')".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let none = [ExecutionPlan::default()];
        assert!(named(&none, "<Unread Column=\"email\" />"));
        assert!(named(&[plan], ""));
        assert!(!named(&none, "<Unread Column=\"city\" />"));
    }

    #[test]
    fn a_plan_that_does_not_quote_its_strings_is_left_out() {
        for dialect in [PlanDialect::Databricks, PlanDialect::BigQuery] {
            let plan = ExecutionPlan {
                dialect: Some(dialect),
                ..Default::default()
            };
            assert!(plan_without_values("SELECT 1", &plan).is_none());
        }
    }

    #[test]
    fn a_plan_is_cleaned_in_every_text_and_keeps_its_figures() {
        let plan = ExecutionPlan {
            dialect: Some(PlanDialect::SqlServer),
            total_subtree_cost: 12.5,
            nodes: vec![PlanNode {
                id: 7,
                physical_op: "Index Seek".into(),
                estimated_rows: 41.0,
                filter: Some("[email]='ann@x.org'".into()),
                ..Default::default()
            }],
            parameters: vec![PlanParameter {
                name: "@p".into(),
                compiled_value: Some("(5551234)".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let sql = "SELECT * FROM users";
        let shown = plan_without_values(sql, &plan).expect("a plan");
        assert_eq!(shown.nodes[0].filter.as_deref(), Some("[email]='[masked]'"));
        assert_eq!(
            shown.parameters[0].compiled_value.as_deref(),
            Some("('[masked]')")
        );
        assert_eq!(shown.nodes[0].physical_op, "Index Seek");
        assert_eq!(shown.nodes[0].id, 7);
        assert_eq!(shown.nodes[0].estimated_rows, 41.0);
        assert_eq!(shown.total_subtree_cost, 12.5);
    }
}
