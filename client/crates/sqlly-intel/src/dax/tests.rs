use super::*;
use crate::intellisense::HoverInfo;
use crate::kql::KqlTokenKind as K;

fn schema() -> DaxSchema {
    let column = |name: &str, ty: &str, description: Option<&str>| DaxColumn {
        name: name.into(),
        data_type: ty.into(),
        measure: ty == "measure",
        description: description.map(str::to_string),
    };
    DaxSchema {
        tables: vec![
            DaxTable {
                name: "Date".into(),
                description: None,
                columns: vec![
                    column("Year", "int64", None),
                    column("Date", "dateTime", None),
                ],
            },
            DaxTable {
                name: "Sales Orders".into(),
                description: Some("One row per line".into()),
                columns: vec![
                    column("Amount", "decimal", None),
                    column("Order Date", "dateTime", None),
                    column(
                        "Total Sales",
                        "measure",
                        Some("= SUM('Sales Orders'[Amount])"),
                    ),
                ],
            },
        ],
    }
}

/// Completes at the `^` in `marked`.
fn at(marked: &str) -> (String, DaxCompletion) {
    let cursor = marked.find('^').unwrap();
    let text = marked.replacen('^', "", 1);
    let found = complete(&text, cursor, &schema(), None);
    (text, found)
}

fn labels(marked: &str) -> Vec<String> {
    at(marked).1.items.into_iter().map(|i| i.label).collect()
}

/// The text after accepting the first item.
fn accept(marked: &str) -> String {
    let (text, found) = at(marked);
    let item = &found.items[0];
    let (start, end) = item.replace_span.unwrap();
    format!("{}{}{}", &text[..start], item.insert_text, &text[end..])
}

#[test]
fn the_function_reference_is_complete_and_well_formed() {
    assert!(functions().len() > 450);
    let mut names = std::collections::HashSet::new();
    for f in functions() {
        assert!(names.insert(&f.name), "{} twice", f.name);
        assert!(f.summary.ends_with('.'), "{}", f.name);
        for p in &f.signatures[0].params {
            assert!(
                !p.name.contains(['[', ']', '|', '.']),
                "{}: {}",
                f.name,
                p.name
            );
        }
    }
    let calculate = function("calculate").unwrap();
    assert_eq!(
        calculate.signatures[0].label("CALCULATE").0,
        "CALCULATE(expression[, filter1][, filter2], …)"
    );
}

#[test]
fn names_are_offered_with_the_quoting_they_need() {
    assert_eq!(accept("EVALUATE 'Sal^"), "EVALUATE 'Sales Orders'");
    // The closing mark the editor typed is replaced, not doubled.
    assert_eq!(accept("EVALUATE 'Sal^'"), "EVALUATE 'Sales Orders'");
    assert_eq!(accept("EVALUATE Sal^"), "EVALUATE 'Sales Orders'");
    assert_eq!(
        accept("EVALUATE VALUES('Sales Orders'[ord^])"),
        "EVALUATE VALUES('Sales Orders'[Order Date])"
    );
    assert_eq!(accept("EVALUATE {[tot^}"), "EVALUATE {[Total Sales]}");
    assert_eq!(
        accept("EVALUATE FILTER('Date', Yea^"),
        "EVALUATE FILTER('Date', 'Date'[Year]"
    );
}

#[test]
fn a_bracket_after_a_table_lists_only_that_table() {
    let mut found = labels("EVALUATE VALUES('Date'[^");
    found.sort();
    assert_eq!(found, ["Date", "Year"]);
    assert_eq!(labels("EVALUATE {[^"), ["Total Sales"]);
}

#[test]
fn what_the_query_defines_is_offered() {
    let script = "DEFINE MEASURE 'Date'[Margin] = 1 VAR Cut = 3 EVALUATE {^}";
    let found = labels(script);
    assert_eq!(found[0], "Cut");
    assert!(found.contains(&"[Margin]".to_string()));
}

#[test]
fn keywords_follow_the_position() {
    assert_eq!(labels("^"), ["DEFINE", "EVALUATE", "SELECT"]);
    let define = labels("DEFINE ^");
    assert!(define.contains(&"MEASURE".to_string()) && !define.contains(&"SUM".to_string()));
    assert!(labels("EVALUATE 'Date' ord^").contains(&"ORDER BY".to_string()));
    assert_eq!(
        accept("SELECT * FROM $SYSTEM.TMSCHEMA_MEA^"),
        "SELECT * FROM $SYSTEM.TMSCHEMA_MEASURES"
    );
}

#[test]
fn nothing_is_offered_inside_text_comments_or_new_names() {
    for marked in [
        "EVALUATE {\"Sal^",
        "EVALUATE T // Sal^",
        "EVALUATE /* Sal^",
        "DEFINE VAR Sal^",
        "EVALUATE {12^",
    ] {
        assert!(labels(marked).is_empty(), "{marked}");
    }
}

#[test]
fn hovering_a_measure_shows_its_formula() {
    let text = "EVALUATE ROW(\"x\", [Total Sales])";
    let (info, span) = hover_at(text, text.find("Total").unwrap(), &schema()).unwrap();
    assert_eq!(&text[span.0..span.1], "[Total Sales]");
    let HoverInfo::Column { column, .. } = info else {
        panic!("{info:?}")
    };
    assert_eq!(
        column.description.as_deref(),
        Some("= SUM('Sales Orders'[Amount])")
    );
    let (info, _) = hover_at(text, text.find("ROW").unwrap(), &schema()).unwrap();
    assert!(matches!(info, HoverInfo::Builtin(f) if f.name == "ROW"));
}

#[test]
fn signature_help_follows_the_argument() {
    let help = |marked: &str| {
        let cursor = marked.find('^').unwrap();
        signature_help_at(&marked.replacen('^', "", 1), cursor)
    };
    let found = help("EVALUATE DIVIDE(SUM(T[a], 1), ^").unwrap();
    assert!(found.label.starts_with("DIVIDE("));
    assert_eq!(found.active_parameter, Some(1));
    let (start, end) = found.parameter_ranges[1];
    assert_eq!(&found.label[start..end], "denominator");
    assert_eq!(
        help("EVALUATE DIVIDE(SUM(T[a^").unwrap().label,
        "SUM(column)"
    );
    assert!(help("EVALUATE {1, ^").is_none());
    assert!(help("EVALUATE DIVIDE(1, 2)^").is_none());
}

fn codes(text: &str) -> Vec<(&'static str, String)> {
    diagnostics(text, &schema())
        .into_iter()
        .map(|d| (d.code, text[d.start..d.end].to_string()))
        .collect()
}

#[test]
fn certain_mistakes_are_reported() {
    let found = |code, text: &str| vec![(code, text.to_string())];
    assert_eq!(codes("EVALUATE {\"a}"), found("DAX001", "\"a}"));
    assert_eq!(codes("EVALUATE ROW(\"a\", 1"), found("DAX002", "("));
    assert_eq!(codes("EVALUATE {1})"), found("DAX002", ")"));
    assert_eq!(codes("DEFINE VAR x = 1"), found("DAX003", "DEFINE"));
    assert_eq!(codes("EVALUATE 'Sale'"), found("DAX004", "'Sale'"));
    assert_eq!(
        codes("EVALUATE VALUES('Date'[Yr])"),
        found("DAX005", "[Yr]")
    );
    assert_eq!(codes("EVALUATE {[Totl]}"), found("DAX006", "[Totl]"));
}

#[test]
fn names_the_query_makes_up_are_not_mistakes() {
    for text in [
        "DEFINE MEASURE 'Date'[M] = 1 EVALUATE {[M], 'Date'[M]}",
        "DEFINE TABLE 'New' = {1} EVALUATE 'New'",
        "EVALUATE FILTER(ADDCOLUMNS('Date', \"Next\", [Year] + 1), [Next] > 3)",
        "EVALUATE FILTER({1, 2}, [Value] > 1)",
        "EVALUATE SELECTCOLUMNS(INFO.VIEW.TABLES(), [Name])",
        "EVALUATE 'sales orders'",
        "SELECT [Whatever] ON 0 FROM [Model]",
    ] {
        assert_eq!(codes(text), vec![], "{text}");
    }
    // Without a model nothing is said about names.
    assert!(diagnostics("EVALUATE 'X'", &DaxSchema::default()).is_empty());
}

#[test]
fn highlighting_carries_open_literals_across_lines() {
    let text = "/* a\nb */ EVALUATE SUM('T'[a]) -- x\n{\"p\nq\", 1}";
    let states = line_states(text);
    let kinds: Vec<Vec<(String, K)>> = text
        .split('\n')
        .zip(&states)
        .map(|(line, state)| {
            classify_line(line, *state)
                .0
                .into_iter()
                .map(|t| (line[t.start..t.end].to_string(), t.kind))
                .collect()
        })
        .collect();
    let expect = |items: &[(&str, K)]| -> Vec<(String, K)> {
        items.iter().map(|(t, k)| (t.to_string(), *k)).collect()
    };
    assert_eq!(kinds[0], expect(&[("/* a", K::Comment)]));
    assert_eq!(
        kinds[1],
        expect(&[
            ("b */", K::Comment),
            ("EVALUATE", K::Operator),
            ("SUM", K::Function),
            ("'T'", K::Type),
            ("-- x", K::Comment),
        ])
    );
    assert_eq!(kinds[2], expect(&[("\"p", K::String)]));
    assert_eq!(kinds[3], expect(&[("q\"", K::String), ("1", K::Number)]));
}

#[test]
fn no_position_in_any_script_panics() {
    for text in [
        "DEFINE MEASURE 'T'[é🎉] = VAR x = \"ü\" RETURN x\nEVALUATE FILTER('T', [é🎉] > 1) // ß",
        "'[\"(/*",
        "$SYSTEM.é",
    ] {
        for cursor in 0..=text.len() + 1 {
            let _ = complete(text, cursor, &schema(), None);
            let _ = hover_at(text, cursor, &schema());
            let _ = signature_help_at(text, cursor);
            let _ = statement_range_at(text, cursor);
        }
        for end in (0..=text.len()).filter(|i| text.is_char_boundary(*i)) {
            let _ = diagnostics(&text[..end], &schema());
            let _ = line_states(&text[..end]);
        }
    }
}

/// Text as it is typed, with the caret anywhere in it and behind it.
#[test]
fn half_typed_text_never_panics() {
    for text in [
        "--",
        "--\n\n",
        "\n-- x\n  \n",
        "//\r\n\r\n",
        "/* a */ /*",
        "EVALUATE 'Sales Orders'\n\nEVALUATE ROW(\"é\", [Total Sales])\n\n  \n",
        "DEFINE VAR é = {(1, \"🎉\")}\r\nEVALUATE FILTER('Date', 'Date'[Year] IN {1})\r\n",
        "CALCULATE(SUM('Sales Orders'[Amount]), ",
        "SELECT * FROM $SYSTEM.DISCOVER_SESSIONS; ",
        "``` { } \" ' [ ü 表 🎉",
    ] {
        for end in (0..=text.len()).filter(|i| text.is_char_boundary(*i)) {
            let typed = &text[..end];
            for cursor in 0..=typed.len() + 2 {
                let _ = complete(typed, cursor, &schema(), None);
                let _ = hover_at(typed, cursor, &schema());
                let _ = signature_help_at(typed, cursor);
                let _ = statement_range_at(typed, cursor);
            }
            for d in diagnostics(typed, &schema()) {
                assert!(typed.get(d.start..d.end).is_some(), "{typed:?}: {d:?}");
            }
            for (line, state) in typed.split('\n').zip(line_states(typed)) {
                for t in classify_line(line, state).0 {
                    assert!(line.get(t.start..t.end).is_some(), "{line:?}: {t:?}");
                }
            }
        }
    }
}
