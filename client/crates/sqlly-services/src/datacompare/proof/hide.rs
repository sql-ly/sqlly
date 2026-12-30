//! Keeping values of masked columns out of a report. They are compared like
//! any others; only what is shown of them is replaced, as in the results grid.

use sqlly_core::MaskingOverrides;

use super::plan::TableName;
use super::report::{NotRun, Shown, TableReport, Totals};
use super::structure::{Finding, FindingKind};
use crate::masking::{MASKED, MaskingRules, mask_error_values_for_people, table_column_is_masked};

/// Stands for a total that differs from the hidden one on the source.
const MASKED_OTHER: &str = "[masked, not the same]";

pub fn is_hidden(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    table: &TableName,
    column: &str,
) -> bool {
    let schema = Some(table.schema.as_str()).filter(|schema| !schema.is_empty());
    table_column_is_masked(rules, overrides, schema, &table.table, column)
}

/// NULL stays, as it does everywhere else values are masked.
pub fn shown(value: &mut Shown) {
    if value.text.is_some() {
        *value = Shown {
            text: Some(MASKED.to_string()),
            length: 0,
            shortened: false,
        };
    }
}

/// Whether both sides' totals agree is part of the verdict, so that much stays.
pub fn totals(source: &mut Option<Totals>, target: &mut Option<Totals>) {
    fn one(a: Option<&mut String>, b: Option<&mut String>) {
        let same = a.as_deref() == b.as_deref();
        let both = a.is_some() && b.is_some();
        if let Some(a) = a {
            *a = MASKED.to_string();
        }
        if let Some(b) = b {
            *b = if both && !same { MASKED_OTHER } else { MASKED }.to_string();
        }
    }
    let (mut a, mut b) = (source.as_mut(), target.as_mut());
    macro_rules! hide {
        ($($part:ident),*) => {$(
            one(
                a.as_mut().and_then(|t| t.$part.as_mut()),
                b.as_mut().and_then(|t| t.$part.as_mut()),
            );
        )*};
    }
    hide!(minimum, maximum, sum);
}

/// `hidden` says it for each of the report's columns. Hiding twice changes
/// nothing more.
pub fn table(report: &mut TableReport, hidden: &[bool]) {
    if !hidden.contains(&true) {
        return;
    }
    let is_hidden: Vec<(String, bool)> = report
        .columns
        .iter()
        .zip(hidden)
        .map(|(column, hidden)| (column.source.clone(), *hidden))
        .collect();
    let named = |name: &str| is_hidden.iter().any(|(n, hidden)| *hidden && n == name);
    let key: Vec<bool> = if report.key.is_empty() {
        let compared = report.columns.iter().zip(hidden);
        compared
            .filter(|(column, _)| column.is_compared())
            .map(|(_, hidden)| *hidden)
            .collect()
    } else {
        report.key.iter().map(|name| named(name)).collect()
    };
    for example in &mut report.examples {
        for (value, _) in example.key.iter_mut().zip(&key).filter(|(_, hide)| **hide) {
            shown(value);
        }
        for cell in example.cells.iter_mut().filter(|c| named(&c.column)) {
            cell.source.iter_mut().for_each(shown);
            cell.target.iter_mut().for_each(shown);
        }
    }
    for (column, _) in report.columns.iter_mut().zip(hidden).filter(|(_, h)| **h) {
        totals(&mut column.source_totals, &mut column.target_totals);
    }
    if let Some(NotRun::Failed { message }) = &mut report.not_run {
        // A server's error may quote the value it stumbled over. Names stay.
        let names: Vec<&str> = [&report.source, &report.target]
            .into_iter()
            .flatten()
            .flat_map(|t| [t.schema.as_str(), t.table.as_str()])
            .chain(
                report
                    .columns
                    .iter()
                    .flat_map(|c| [c.source.as_str(), c.target.as_str()]),
            )
            .collect();
        *message = mask_error_values_always(&names.join(" "), message);
    }
}

/// An automatic number that lags behind is told with the highest value in its
/// column and a number close to it. Without them it is still a problem.
pub fn numbers(findings: &mut [Finding], is_hidden: impl Fn(&TableName, &str) -> bool) {
    for finding in findings {
        if finding.kind == FindingKind::AutomaticNumberBehind
            && finding.columns.iter().any(|c| is_hidden(&finding.table, c))
        {
            finding.source_value = None;
            finding.target_value = None;
        }
    }
}

fn mask_error_values_always(names: &str, message: &str) -> String {
    let on = MaskingRules {
        enabled: true,
        patterns: Vec::new(),
    };
    // `*` reads every column, so a masked one too.
    let own = MaskingOverrides::default();
    let sql = format!("SELECT * FROM {names}");
    mask_error_values_for_people(None, &on, &own, &sql, &sql, message)
}

#[cfg(test)]
mod tests {
    use super::super::report::tests::matched;
    use super::*;

    fn total(text: &str) -> Option<Totals> {
        Some(Totals {
            values: Some(3),
            minimum: Some(text.into()),
            maximum: Some("z".into()),
            sum: None,
        })
    }

    #[test]
    fn hidden_totals_agree_or_differ_as_before() {
        for (other, agree) in [("ann", true), ("bob", false)] {
            let mut report = matched();
            report.columns[0].source_totals = total("ann");
            report.columns[0].target_totals = total(other);
            assert_eq!(report.columns[0].totals_agree(), Some(agree));
            let verdict = report.decide();
            for _ in 0..2 {
                let hidden = vec![true; report.columns.len()];
                table(&mut report, &hidden);
                assert_eq!(report.columns[0].totals_agree(), Some(agree));
                assert_eq!(report.decide(), verdict);
            }
            let text = format!("{:?}", report.columns[0]);
            assert!(!text.contains("ann") && !text.contains("bob"), "{text}");
        }
    }

    #[test]
    fn an_error_keeps_its_names_but_not_the_value() {
        let mut report = matched();
        let column = report.columns[0].source.clone();
        let message = format!("cannot convert 'ann@x.org' in \"{column}\"");
        let failed = |message: &str| {
            Some(NotRun::Failed {
                message: message.into(),
            })
        };
        report.not_run = failed(&message);
        let none = vec![false; report.columns.len()];
        table(&mut report, &none);
        assert_eq!(report.not_run, failed(&message));
        let all = vec![true; report.columns.len()];
        table(&mut report, &all);
        let expected = format!("cannot convert '[masked]' in \"{column}\"");
        assert_eq!(report.not_run, failed(&expected));
    }
}
