use super::*;
use crate::graph::studio::relational::tests::sales;
use proptest::prelude::*;
use serde_json::json;

fn schema() -> StudioSchema {
    sales().build()
}

fn ok(text: &str) -> ParsedSearch {
    parse_search(&schema(), text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn err(text: &str) -> SearchError {
    match parse_search(&schema(), text) {
        Err(e) => e,
        Ok(p) => panic!("{text} parsed: {p:?}"),
    }
}

/// The text the error points at.
fn at<'a>(text: &'a str, e: &SearchError) -> &'a str {
    &text[e.span.clone()]
}

fn cmp(property: &str, op: CompareOp, value: Value) -> Predicate {
    Predicate::Compare {
        alias: String::new(),
        property: property.into(),
        op,
        value,
    }
}

#[test]
fn key_lookup() {
    let p = ok("Customer 42");
    assert_eq!(p.spec.node_type, TypeId::new("dbo.Customer"));
    assert_eq!(p.spec.key, Some(vec![KeyValue::Int(42)]));
    assert_eq!(p.spec.filter, None);
    assert_eq!(p.spec.limits.rows, DEFAULT_SEARCH_LIMIT);
    assert!(p.warnings.is_empty());
    assert_eq!(
        ok("customer 42").spec.node_type,
        TypeId::new("dbo.Customer")
    );
    assert_eq!(
        ok("dbo.Customer 42").spec.node_type,
        TypeId::new("dbo.Customer")
    );
}

#[test]
fn composite_key_lookup() {
    let p = ok("OrderLine 7, 3");
    assert_eq!(p.spec.key, Some(vec![KeyValue::Int(7), KeyValue::Int(3)]));
    let text = "OrderLine 7";
    let e = err(text);
    assert!(
        e.message.contains("keyed by 2 (OrderId, ProductId)"),
        "{}",
        e.message
    );
    assert_eq!(at(text, &e), "7");
}

#[test]
fn quoted_type_names() {
    assert_eq!(ok("[Order] 5").spec.key, Some(vec![KeyValue::Int(5)]));
    assert_eq!(
        ok("\"OrderLine\" 1, 2").spec.node_type,
        TypeId::new("dbo.OrderLine")
    );
}

#[test]
fn key_values_are_typed_by_the_key_column() {
    let text = "Customer abc";
    let e = err(text);
    assert_eq!(at(text, &e), "abc");
    assert!(
        e.message.contains("not a valid int for `CustomerId`"),
        "{}",
        e.message
    );
    // A string key column keeps leading zeros and text.
    let s = crate::graph::studio::relational::tests::Catalog::new(
        sqlly_lang::sqlmodel::Dialect::Postgres,
    )
    .table("", "zip", &[("code", "varchar(5)", false)])
    .pk("", "zip", &["code"])
    .build();
    let p = parse_search(&s, "zip 02134").unwrap();
    assert_eq!(p.spec.key, Some(vec![KeyValue::Text("02134".into())]));
}

#[test]
fn where_filter_with_bare_words() {
    let p = ok("Employee where Department = Finance");
    assert_eq!(
        p.spec.filter,
        Some(cmp("Department", CompareOp::Eq, json!("Finance")))
    );
    assert!(p.broad_scan(), "Department has no index");
    let p = ok("employee WHERE department = Human Resources");
    assert_eq!(
        p.spec.filter,
        Some(cmp("Department", CompareOp::Eq, json!("Human Resources"))),
        "property comes back with the schema's spelling"
    );
}

#[test]
fn and_or_parentheses_not() {
    let p = ok("Order where Total > 100 and Status = 'Open'");
    assert_eq!(
        p.spec.filter,
        Some(Predicate::And(vec![
            cmp("Total", CompareOp::Gt, json!(100)),
            cmp("Status", CompareOp::Eq, json!("Open")),
        ]))
    );
    let p = ok("Order where (Status = 'Open' or Status = \"Held\") and not Total < 5.5");
    assert_eq!(
        p.spec.filter,
        Some(Predicate::And(vec![
            Predicate::Or(vec![
                cmp("Status", CompareOp::Eq, json!("Open")),
                cmp("Status", CompareOp::Eq, json!("Held")),
            ]),
            Predicate::Not(Box::new(cmp("Total", CompareOp::Lt, json!(5.5)))),
        ]))
    );
}

#[test]
fn contains_and_prefix_shorthand() {
    let p = ok("Product name ~ choc");
    assert_eq!(
        p.spec.filter,
        Some(cmp("Name", CompareOp::Contains, json!("choc")))
    );
    assert!(p.broad_scan(), "contains always scans");
    let p = ok("Customer CustomerName ^ Al");
    assert_eq!(
        p.spec.filter,
        Some(cmp("CustomerName", CompareOp::StartsWith, json!("Al")))
    );
    assert!(!p.broad_scan(), "prefix on an indexed column");
    let text = "Order where Total ~ 5";
    let e = err(text);
    assert_eq!(at(text, &e), "~");
}

#[test]
fn property_without_type_is_explained() {
    let text = "name ^ Al";
    let e = err(text);
    assert_eq!(at(text, &e), "name");
    assert!(
        e.message.contains("start with an entity type"),
        "{}",
        e.message
    );
}

#[test]
fn dates_numbers_null() {
    let p = ok("Order where PlacedAt >= 2024-11-01");
    assert_eq!(
        p.spec.filter,
        Some(cmp("PlacedAt", CompareOp::GtEq, json!("2024-11-01")))
    );
    let text = "Order where PlacedAt = November";
    let e = err(text);
    assert_eq!(at(text, &e), "November");
    assert_eq!(
        ok("Employee where ManagerId is null").spec.filter,
        Some(cmp("ManagerId", CompareOp::IsNull, Value::Null))
    );
    assert_eq!(
        ok("Employee where ManagerId is not null").spec.filter,
        Some(cmp("ManagerId", CompareOp::IsNotNull, Value::Null))
    );
    assert_eq!(
        ok("Employee where ManagerId = NULL").spec.filter,
        Some(cmp("ManagerId", CompareOp::IsNull, Value::Null))
    );
    assert_eq!(
        ok("Employee where ManagerId <> null").spec.filter,
        Some(cmp("ManagerId", CompareOp::IsNotNull, Value::Null))
    );
    let text = "Employee where ManagerId < null";
    assert_eq!(at(text, &err(text)), "null");
    let text = "Order where Total > lots";
    assert_eq!(at(text, &err(text)), "lots");
    assert_eq!(
        ok("Order where Total >= -3").spec.filter,
        Some(cmp("Total", CompareOp::GtEq, json!(-3)))
    );
}

#[test]
fn errors_point_at_the_token() {
    for (text, token, needle) in [
        ("Custmer 42", "Custmer", "did you mean `Customer`"),
        (
            "Employee where Departmnet = x",
            "Departmnet",
            "did you mean `Department`",
        ),
        (
            "Customer where CustomerName = 'open",
            "'open",
            "missing closing '",
        ),
        ("Customer 42 )", ")", "unmatched"),
        (
            "Customer where Region Finance",
            "Finance",
            "expected an operator",
        ),
        (
            "Customer where Region = 'x' Region",
            "Region",
            "expected `and`",
        ),
        ("Customer where Region ! 3", "!", "followed by `=`"),
        ("Customer where Region = ;", ";", "unexpected"),
        ("Customer where (Region = 'x'", "(", "missing `)`"),
    ] {
        let e = err(text);
        assert_eq!(at(text, &e), token, "{text}: {}", e.message);
        assert!(e.message.contains(needle), "{text}: {}", e.message);
    }
    let e = err("Customer where Region =");
    assert_eq!(e.span, 23..23, "end-of-input errors point at the end");
    assert!(err("").message.contains("Customer 42"));
}

#[test]
fn keyless_type_refuses_key_lookup() {
    let s = crate::graph::studio::relational::tests::Catalog::new(
        sqlly_lang::sqlmodel::Dialect::SqlServer,
    )
    .table("dbo", "Log", &[("Msg", "nvarchar(100)", true)])
    .build();
    let e = parse_search(&s, "Log 1").unwrap_err();
    assert!(
        e.message.contains("no primary or unique key"),
        "{}",
        e.message
    );
    assert!(parse_search(&s, "Log where Msg ~ boom").is_ok());
}

#[test]
fn malicious_text_stays_a_value_g17() {
    let p = ok("Customer where CustomerName = 'x''; DROP TABLE Customer; --'");
    assert_eq!(
        p.spec.filter,
        Some(cmp(
            "CustomerName",
            CompareOp::Eq,
            json!("x'; DROP TABLE Customer; --")
        ))
    );
    // A property name that is not in the schema never reaches the spec.
    let text = "Customer where [CustomerName]; DROP TABLE x = 1";
    assert!(parse_search(&schema(), text).is_err());
}

#[test]
fn deep_nesting_is_an_error_not_a_crash() {
    let text = format!("Customer where {}Region = 1", "(".repeat(500));
    let e = err(&text);
    assert!(e.message.contains("nested too deeply"));
    let text = format!("Customer where {}Region = 1", "not ".repeat(500));
    assert!(err(&text).message.contains("nested too deeply"));
}

// ---- suggestions ------------------------------------------------------

fn labels(s: &[Suggestion]) -> Vec<&str> {
    s.iter().map(|s| s.label.as_str()).collect()
}

#[test]
fn suggests_types_first() {
    let s = schema();
    let all = suggest(&s, "", 0, &RecentValues::default());
    assert_eq!(all.len(), s.node_types.len());
    let cus = suggest(&s, "cus", 3, &RecentValues::default());
    assert_eq!(labels(&cus), vec!["Customer"]);
    assert_eq!(cus[0].replace, 0..3);
    assert_eq!(cus[0].kind, SuggestionKind::NodeType);
    // Caret inside the first word: only the text before it counts.
    let mid = suggest(&s, "Ordxx 4", 3, &RecentValues::default());
    assert_eq!(labels(&mid), vec!["Order", "OrderLine"]);
    // Substring fallback.
    assert_eq!(
        labels(&suggest(&s, "line", 4, &RecentValues::default())),
        vec!["OrderLine"]
    );
}

#[test]
fn suggests_keys_where_and_properties_after_type() {
    let s = schema();
    let out = suggest(&s, "Customer ", 9, &RecentValues::default());
    let l = labels(&out);
    assert_eq!(l[0], "<CustomerId>");
    assert!(l.contains(&"where"));
    assert!(l.contains(&"Region"));
    let out = suggest(&s, "Customer where Reg", 18, &RecentValues::default());
    assert_eq!(labels(&out), vec!["Region"]);
    assert_eq!(out[0].replace, 15..18);
}

#[test]
fn suggests_operators_by_property_type() {
    let s = schema();
    let text_ops = labels(&suggest(
        &s,
        "Customer where Region ",
        22,
        &RecentValues::default(),
    ))
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    assert!(text_ops.contains(&"~".to_string()));
    assert!(text_ops.contains(&"is null".to_string()));
    let num_ops = suggest(&s, "Order where Total ", 18, &RecentValues::default());
    assert!(!labels(&num_ops).contains(&"~"));
    assert!(labels(&num_ops).contains(&">="));
    // Shorthand form without `where`.
    let short = suggest(&s, "Product Name ", 13, &RecentValues::default());
    assert!(labels(&short).contains(&"^"));
}

#[test]
fn suggests_recent_values_and_connectives() {
    let s = schema();
    let mut recent = RecentValues::default();
    let p = parse_search(&s, "Customer where Region = 'North East' or Region = West").unwrap();
    recent.record(&p.spec);
    let text = "Customer where Region = ";
    let out = suggest(&s, text, text.len(), &recent);
    assert_eq!(labels(&out), vec!["North East", "West", "null"]);
    assert_eq!(out[0].insert, "'North East'");
    assert_eq!(out[1].insert, "West");
    let text = "Customer where Region = N";
    assert_eq!(
        labels(&suggest(&s, text, text.len(), &recent)),
        vec!["North East", "null"]
    );
    let text = "Customer where Region = West ";
    assert_eq!(
        labels(&suggest(&s, text, text.len(), &recent)),
        vec!["and", "or"]
    );
    let text = "Customer where Region = West or ";
    assert!(labels(&suggest(&s, text, text.len(), &recent)).contains(&"CustomerName"));
    // Recent values are per type and property.
    assert!(
        recent
            .values(&TypeId::new("dbo.Order"), "Region")
            .is_empty()
    );
}

#[test]
fn suggestion_names_are_quoted_when_needed() {
    let s = crate::graph::studio::relational::tests::Catalog::new(
        sqlly_lang::sqlmodel::Dialect::SqlServer,
    )
    .table("dbo", "Order Details", &[("Unit Price", "money", false)])
    .pk("dbo", "Order Details", &["Unit Price"])
    .build();
    let out = suggest(&s, "Ord", 3, &RecentValues::default());
    assert_eq!(out[0].insert, "[Order Details]");
    let text = "[Order Details] where ";
    let out = suggest(&s, text, text.len(), &RecentValues::default());
    assert_eq!(out[0].insert, "[Unit Price]");
    let p = parse_search(&s, "[Order Details] where [unit price] > 3").unwrap();
    assert_eq!(
        p.spec.filter,
        Some(cmp("Unit Price", CompareOp::Gt, json!(3)))
    );
}

fn token_soup() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        Just("Customer".to_string()),
        Just("Order".to_string()),
        Just("OrderLine".to_string()),
        Just("where".to_string()),
        Just("and".to_string()),
        Just("or".to_string()),
        Just("not".to_string()),
        Just("is".to_string()),
        Just("null".to_string()),
        Just("Region".to_string()),
        Just("Total".to_string()),
        Just("PlacedAt".to_string()),
        Just("=".to_string()),
        Just("~".to_string()),
        Just("^".to_string()),
        Just(">=".to_string()),
        Just("(".to_string()),
        Just(")".to_string()),
        Just(",".to_string()),
        Just("'x''y".to_string()),
        Just("\"".to_string()),
        Just("[".to_string()),
        Just("42".to_string()),
        Just("-1.5".to_string()),
        Just("2024-11-01".to_string()),
        "[^ ]{0,4}",
    ];
    prop::collection::vec(piece, 0..12).prop_map(|v| v.join(" "))
}

fn all_props(p: &Predicate) -> Vec<String> {
    p.properties()
        .into_iter()
        .map(|(_, p)| p.to_string())
        .collect()
}

proptest! {
    #[test]
    fn parser_never_panics(text in ".{0,40}") {
        let _ = parse_search(&schema(), &text);
    }

    #[test]
    fn suggest_never_panics(text in ".{0,30}", cursor in 0usize..40) {
        let _ = suggest(&schema(), &text, cursor, &RecentValues::default());
    }

    #[test]
    fn resolved_names_always_come_from_the_schema(text in token_soup()) {
        let s = schema();
        let _ = suggest(&s, &text, text.len(), &RecentValues::default());
        if let Ok(p) = parse_search(&s, &text) {
            let node = s.node_type(&p.spec.node_type).expect("resolved type");
            if let Some(f) = &p.spec.filter {
                for prop in all_props(f) {
                    prop_assert!(node.properties.iter().any(|q| q.name == prop), "{prop}");
                }
            }
            if let Some(k) = &p.spec.key {
                prop_assert_eq!(k.len(), node.key.len());
            }
        }
    }
}
