use std::collections::BTreeMap;
use std::path::Path;

use chrono::{TimeZone as _, Utc};
use serde_json::{Value, json};
use sqlly_core::{CellValue, DatabaseType, MaskingOverrides, ResultColumn};

use super::build::{BuildError, BuildInput, HeldReason, Published, View, build};
use super::live::{LiveReply, LiveRequest, Package, PackageError, live_page, refusal, values};
use super::page::{policy, render, script_hash};
use super::spec::{CellChoice, Layout, PublishSpec, SpecError, Takeaway, is_site, sidecar};
use super::*;
use crate::masking::MaskingRules;
use crate::notebook::fingerprint::Fingerprint;
use crate::notebook::run_record::doc_hash;
use crate::notebook::{
    Cell, CellKind, CellOutput, Completeness, Dialects, ExecutionPolicy, NotebookDoc, ParamType,
    ParamValue, ParameterDef, Provenance, ResolvedParams,
};
use crate::report::{RenderOptions, ReportLabels};

fn s(text: &str) -> CellValue {
    CellValue::String(text.into())
}

fn cell(id: &str, kind: CellKind, source: &str, spec: Value) -> Cell {
    let mut cell = Cell::new(id, kind, ExecutionPolicy::default());
    cell.name = Some(id.into());
    cell.source = source.into();
    cell.spec = spec;
    cell
}

fn output(columns: &[(&str, &str)], rows: Vec<Vec<CellValue>>) -> CellOutput {
    CellOutput {
        columns: columns
            .iter()
            .map(|(name, data_type)| ResultColumn {
                name: (*name).into(),
                data_type: (*data_type).into(),
                nullable: true,
            })
            .collect(),
        row_count: rows.len() as u64,
        rows: std::sync::Arc::new(rows),
        completeness: Completeness::Complete,
        elapsed_ms: 1,
        run_id: "r_secret_run".into(),
        fingerprint: Fingerprint("f".into()),
        provenance: Provenance {
            connection_label: "Prod-Sales-Host".into(),
            database: Some("sales_db".into()),
            extracted_at: Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 0).single(),
            ..Provenance::default()
        },
        freshness: Default::default(),
    }
}

/// A notebook, its outputs and the author's choices.
struct Case {
    doc: NotebookDoc,
    outputs: BTreeMap<String, CellOutput>,
    spec: PublishSpec,
    params: ResolvedParams,
    rules: MaskingRules,
    overrides: BTreeMap<String, MaskingOverrides>,
    masks: Vec<String>,
}

impl Case {
    fn new(cells: Vec<Cell>, outputs: Vec<(&str, CellOutput)>) -> Self {
        let mut doc = NotebookDoc::empty("nb", "Sales");
        doc.cells = cells;
        let outputs: BTreeMap<String, CellOutput> = outputs
            .into_iter()
            .map(|(id, o)| (id.to_string(), o))
            .collect();
        let spec = PublishSpec::propose(&doc, &outputs);
        Self {
            doc,
            outputs,
            spec,
            params: ResolvedParams::default(),
            rules: MaskingRules::default(),
            overrides: BTreeMap::new(),
            masks: Vec::new(),
        }
    }

    fn sql(sql: &str, columns: &[(&str, &str)], rows: Vec<Vec<CellValue>>) -> Self {
        Self::new(
            vec![cell("orders", CellKind::Sql, sql, Value::Null)],
            vec![("orders", output(columns, rows))],
        )
    }

    fn try_build(&self) -> Result<Published, BuildError> {
        build(&BuildInput {
            doc: &self.doc,
            outputs: &self.outputs,
            run_doc_hash: &doc_hash(&self.doc),
            spec: &self.spec,
            dialects: &Dialects::single(DatabaseType::Postgres),
            params: &self.params,
            rules: &self.rules,
            overrides: &self.overrides,
            masks: &self.masks,
            labels: &PublishLabels::default(),
            report_labels: ReportLabels::english(),
        })
    }

    fn build(&self) -> Published {
        self.try_build().expect("published")
    }

    fn html(&self) -> String {
        render(
            &self.build(),
            None,
            &PublishLabels::default(),
            &RenderOptions::default(),
        )
    }
}

fn reasons(report: &Published, name: &str) -> Vec<HeldReason> {
    report
        .manifest
        .held
        .iter()
        .filter(|h| h.name.as_deref() == Some(name) || h.cell.as_deref() == Some(name))
        .map(|h| h.reason)
        .collect()
}

const SALES: &[(&str, &str)] = &[("region", "text"), ("revenue", "int8")];

fn sales() -> Vec<Vec<CellValue>> {
    vec![
        vec![s("West"), CellValue::I64(30)],
        vec![s("East"), CellValue::I64(12)],
    ]
}

#[test]
fn the_page_has_no_query_connection_or_run_details() {
    let case = Case::sql("SELECT region, revenue FROM fin.orders_tbl", SALES, sales());
    let html = case.html();
    assert!(html.contains("West") && html.contains("30"));
    for private in [
        "orders_tbl",
        "SELECT",
        "Prod-Sales-Host",
        "sales_db",
        "r_secret_run",
    ] {
        assert!(!html.contains(private), "{private} is in the page");
    }
}

#[test]
fn a_masked_column_stays_out_even_under_another_name() {
    let case = Case::sql(
        "SELECT region, ssn AS reference FROM people",
        &[("region", "text"), ("reference", "text")],
        vec![vec![s("West"), s("078-05-1120")]],
    );
    let report = case.build();
    assert_eq!(reasons(&report, "reference"), [HeldReason::Masked]);
    let html = case.html();
    assert!(!html.contains("078-05-1120") && !html.contains("reference"));
}

#[test]
fn a_result_of_a_document_store_is_held_back_as_a_whole() {
    let columns = &[("region", "text"), ("ssn.number", "text")];
    let rows = vec![vec![s("West"), s("078-05-1120")]];
    let mut case = Case::sql("SELECT region, n AS \"ssn.number\" FROM t", columns, rows);
    let set = |case: &mut Case, engine| {
        case.outputs.get_mut("orders").unwrap().provenance.engine = engine;
    };
    set(&mut case, Some(DatabaseType::MongoDb));
    assert_eq!(case.try_build(), Err(BuildError::Nothing));
    set(&mut case, None);
    let report = case.build();
    let region = reasons(&report, "region");
    assert!(!region.contains(&HeldReason::Untraced) && !region.contains(&HeldReason::MaskingIsOn));
    assert_eq!(reasons(&report, "ssn.number"), [HeldReason::Masked]);
}

#[test]
fn a_column_masked_on_its_connection_stays_out() {
    let mut case = Case::sql("SELECT region, revenue FROM t", SALES, sales());
    let rule = sqlly_core::MaskRule {
        pattern: "revenue".into(),
        scope: sqlly_core::RuleScope::ColumnName,
    };
    case.overrides.insert(
        "orders".into(),
        MaskingOverrides {
            include: vec![rule],
            exclude: vec![],
        },
    );
    assert_eq!(reasons(&case.build(), "revenue"), [HeldReason::Masked]);
}

#[test]
fn a_column_the_author_did_not_list_stays_out() {
    let mut case = Case::sql("SELECT region, revenue FROM t", SALES, sales());
    case.spec.cells[0].columns = vec!["region".into(), "removed_later".into()];
    let report = case.build();
    assert_eq!(reasons(&report, "revenue"), [HeldReason::NotListed]);
    assert_eq!(reasons(&report, "removed_later"), [HeldReason::Gone]);
    assert_eq!(report.manifest.cells[0].columns, ["region"]);
    assert!(!case.html().contains("revenue"));
}

#[test]
fn a_collapsed_cell_stays_out_even_when_listed() {
    let mut case = Case::sql("SELECT region, revenue FROM t", SALES, sales());
    case.doc.cells[0].collapsed = true;
    assert_eq!(case.try_build(), Err(BuildError::Nothing));
}

#[test]
fn a_notebook_changed_since_the_run_is_refused() {
    let case = Case::sql("SELECT region, revenue FROM t", SALES, sales());
    let result = build(&BuildInput {
        doc: &case.doc,
        outputs: &case.outputs,
        run_doc_hash: "an older text",
        spec: &case.spec,
        dialects: &Dialects::single(DatabaseType::Postgres),
        params: &case.params,
        rules: &case.rules,
        overrides: &case.overrides,
        masks: &case.masks,
        labels: &PublishLabels::default(),
        report_labels: ReportLabels::english(),
    });
    assert_eq!(result, Err(BuildError::NotebookChanged));
}

#[test]
fn a_chart_over_a_masked_column_is_held_back() {
    let chart = json!({"input": "orders", "kind": "bar", "x": "region", "y": "pay"});
    let case = Case::new(
        vec![
            cell(
                "orders",
                CellKind::Sql,
                "SELECT region, ssn AS pay FROM t",
                Value::Null,
            ),
            cell("chart", CellKind::Chart, "", chart),
            cell("note", CellKind::Markdown, "Hello", Value::Null),
        ],
        vec![(
            "orders",
            output(
                &[("region", "text"), ("pay", "int8")],
                vec![vec![s("West"), CellValue::I64(987_654)]],
            ),
        )],
    );
    let report = case.build();
    assert_eq!(report.items.len(), 1);
    assert_eq!(reasons(&report, "pay"), [HeldReason::NeedsHeld]);
    assert!(!case.html().contains("987654"));
}

#[test]
fn hostile_text_cannot_leave_its_place() {
    let hostile = "</script><img src=x onerror=alert(1)>";
    let mut case = Case::sql(
        "SELECT region, revenue FROM t",
        SALES,
        vec![
            vec![s(hostile), CellValue::I64(1)],
            vec![s("\"'><svg onload=alert(2)>"), CellValue::I64(2)],
        ],
    );
    case.spec.title = hostile.into();
    case.spec.brand.name = hostile.into();
    case.spec.filters = vec!["region".into()];
    case.spec.cells[0].takeaway = Takeaway::Text(hostile.into());
    case.doc.cells.push(cell(
        "note",
        CellKind::Markdown,
        "<script>alert(3)</script> [x](javascript:alert(4))",
        Value::Null,
    ));
    case.spec.cells.push(CellChoice {
        id: "note".into(),
        ..CellChoice::default()
    });
    let html = case.html();
    assert!(!html.contains("<img src=x") && !html.contains("<svg onload"));
    assert!(!html.contains("javascript:") && !html.contains("alert(3)</script>"));
    // The data and the page's own script, and nothing else.
    assert_eq!(html.matches("<script").count(), 2);
    assert_eq!(html.matches("</script>").count(), 2);
}

#[test]
fn the_policy_allows_the_script_in_the_page_and_nothing_else() {
    use base64::Engine as _;
    use sha2::Digest as _;
    let html = Case::sql("SELECT region, revenue FROM t", SALES, sales()).html();
    let script = html
        .rsplit("<script>")
        .next()
        .and_then(|rest| rest.split("</script>").next())
        .expect("the script");
    assert!(!script.contains('\r'));
    let hash = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(script));
    assert_eq!(hash, script_hash());
    let policy = policy(false);
    assert!(policy.contains("default-src 'none'") && policy.contains("form-action 'none'"));
    assert!(policy.contains(&format!("script-src 'sha256-{hash}'")));
    assert!(!policy.contains("connect-src"));
}

/// The JSON in the page, parsed.
fn island(html: &str) -> Value {
    let from = html.split("id=\"report-data\">").nth(1).expect("the data");
    serde_json::from_str(from.split("</script>").next().unwrap()).expect("JSON")
}

#[test]
fn the_data_holds_only_columns_a_picker_or_figure_reads() {
    let mut case = Case::sql(
        "SELECT region, revenue, note FROM t",
        &[("region", "text"), ("revenue", "int8"), ("note", "text")],
        vec![vec![s("West"), CellValue::I64(3), s("a note")]],
    );
    assert!(island(&case.html()).get("tables").is_none());
    case.spec.filters = vec!["region".into(), "nowhere".into()];
    let data = island(&case.html());
    assert_eq!(data["filters"][0]["o"], json!(["West"]));
    assert_eq!(data["tables"][0]["c"][0]["s"], json!(["West"]));
    assert_eq!(data["tables"][0]["c"][1], Value::Null);
    assert_eq!(
        reasons(&case.build(), "nowhere"),
        [HeldReason::FilterNotShown]
    );
}

#[test]
fn a_figure_follows_filters_only_over_a_whole_shown_table() {
    let chart = json!({"input": "orders", "kind": "bar", "x": "region", "y": "revenue"});
    let kpi = json!({"input": "orders", "tiles": [{"label": "Revenue",
        "kpi": {"value": {"kind": "aggregate", "column": "revenue", "aggregate": "sum"}}}]});
    let mut case = Case::new(
        vec![
            cell(
                "orders",
                CellKind::Sql,
                "SELECT region, revenue FROM t",
                Value::Null,
            ),
            cell("chart", CellKind::Chart, "", chart),
            cell("kpi", CellKind::Kpi, "", kpi),
        ],
        vec![("orders", output(SALES, sales()))],
    );
    // The query's own rows are left out of the first proposal.
    assert_eq!(case.spec.cells.len(), 2);
    case.spec.cells.push(CellChoice {
        id: "orders".into(),
        columns: vec!["region".into(), "revenue".into()],
        takeaway: Takeaway::Off,
    });
    case.spec.filters = vec!["region".into()];
    let data = island(&case.html());
    assert_eq!(data["charts"][0]["t"], json!(0));
    assert_eq!(data["kpis"][0]["a"], json!("sum"));
    // With only part of the rows in the page, a total over them is wrong.
    case.spec.max_rows = 1;
    let data = island(&case.html());
    assert_eq!(data["charts"][0], Value::Null);
    assert_eq!(data["kpis"][0], Value::Null);
}

#[test]
fn a_cut_off_result_says_so() {
    let mut case = Case::sql("SELECT region, revenue FROM t", SALES, sales());
    case.spec.max_rows = 1;
    let report = case.build();
    assert_eq!(report.manifest.cells[0].rows, 1);
    assert_eq!(report.manifest.cells[0].of, Some(2));
    let takeaway = report.items[0].takeaway.as_deref().unwrap();
    assert!(takeaway.starts_with("In the first 1 rows"), "{takeaway}");
    assert!(case.html().contains("Truncated"));
}

#[test]
fn a_result_computed_from_part_of_the_rows_says_so() {
    let mut cut = output(SALES, sales());
    cut.completeness = Completeness::Truncated { cap: 2 };
    let mut case = Case::new(
        vec![
            cell(
                "orders",
                CellKind::Sql,
                "SELECT region, revenue FROM t",
                Value::Null,
            ),
            cell(
                "totals",
                CellKind::Sql,
                "SELECT region, revenue FROM orders",
                json!({"target": "local"}),
            ),
        ],
        // The run kept no word about it on the second result.
        vec![("orders", cut), ("totals", output(SALES, sales()))],
    );
    case.spec.cells.retain(|c| c.id == "totals");
    let report = case.build();
    let View::Table(table) = &report.items[0].view else {
        panic!("a table");
    };
    assert!(!table.completeness.is_complete());
    case.outputs.get_mut("orders").unwrap().completeness = Completeness::Complete;
    let report = case.build();
    let View::Table(table) = &report.items[0].view else {
        panic!("a table");
    };
    assert!(table.completeness.is_complete());
}

#[test]
fn takeaways_state_what_the_rows_show() {
    let of = |columns: &[(&str, &str)], rows| {
        Case::sql("SELECT * FROM t", columns, rows).build().items[0]
            .takeaway
            .clone()
            .unwrap()
    };
    assert_eq!(
        of(SALES, sales()),
        "revenue is highest for West (30) and lowest for East (12)."
    );
    assert_eq!(
        of(
            &[("day", "date"), ("orders", "int4")],
            vec![
                vec![s("2026-02-01"), CellValue::I64(9)],
                vec![s("2026-01-01"), CellValue::I64(4)],
            ],
        ),
        "orders rose from 4 on 2026-01-01 to 9 on 2026-02-01."
    );
    // The same label twice, a tie, an id and no rows: nothing is claimed.
    let twice = vec![
        vec![s("West"), CellValue::I64(1)],
        vec![s("West"), CellValue::I64(2)],
    ];
    assert_eq!(of(SALES, twice), "2 rows.");
    let tie = vec![
        vec![s("West"), CellValue::I64(2)],
        vec![s("East"), CellValue::I64(2)],
    ];
    assert_eq!(of(SALES, tie), "2 rows.");
    assert_eq!(
        of(&[("region", "text"), ("customer_id", "int8")], sales()),
        "2 rows."
    );
    assert_eq!(of(SALES, vec![]), "No rows matched.");
}

#[test]
fn markdown_loses_its_queries_and_sensitive_values() {
    let mut pin = ParameterDef::new("pin", ParamType::String);
    pin.sensitive = true;
    let region = ParameterDef::new("region", ParamType::String);
    let text = "Region {{param.region}}, pin {{param.pin}}\n\n```sql\nSELECT * FROM hidden_t\n```\n\nAfter";
    let mut case = Case::new(
        vec![
            cell("note", CellKind::Markdown, text, Value::Null),
            cell(
                "listed",
                CellKind::Markdown,
                "- item\n\n      SELECT a FROM nested_t",
                Value::Null,
            ),
        ],
        vec![],
    );
    case.doc.parameters = vec![pin, region];
    case.params
        .values
        .insert("pin".into(), ParamValue::Text("8675309".into()));
    case.params
        .values
        .insert("region".into(), ParamValue::Text("EU".into()));
    // A value nobody chose stays out, and the author is told.
    let html = case.html();
    assert!(html.contains("After") && !html.contains("Region EU"));
    assert_eq!(reasons(&case.build(), "region"), [HeldReason::NotListed]);
    case.spec.parameters = vec!["region".into()];
    let html = case.html();
    assert!(html.contains("Region EU"));
    for private in ["8675309", "hidden_t", "nested_t"] {
        assert!(!html.contains(private), "{private} is in the page");
    }
}

#[test]
fn a_query_within_a_line_of_text_is_held_back() {
    for text in [
        "Made with `SELECT pay FROM inline_t`.",
        "- **`SELECT pay FROM inline_t`**",
        "| How |\n| --- |\n| `SELECT pay FROM inline_t` |",
    ] {
        let case = Case::new(
            vec![cell("note", CellKind::Markdown, text, Value::Null)],
            vec![],
        );
        assert_eq!(case.try_build(), Err(BuildError::Nothing), "{text}");
    }
}

fn mask(name: &str) -> sqlly_core::MaskRule {
    sqlly_core::MaskRule {
        pattern: name.into(),
        scope: sqlly_core::RuleScope::ColumnName,
    }
}

#[test]
fn a_column_with_a_mask_format_stays_out_under_any_name() {
    let columns = &[("region", "text"), ("reference", "text")];
    let rows = || vec![vec![s("West"), s("quartz-nine")]];
    let sql = "SELECT region, card AS reference FROM people";
    let mut case = Case::sql(sql, columns, rows());
    assert!(case.html().contains("quartz-nine"));
    case.masks = vec!["card".into()];
    assert_eq!(reasons(&case.build(), "reference"), [HeldReason::Masked]);
    // Neither an exemption nor rules that are switched off show it.
    let exempt = MaskingOverrides {
        include: vec![],
        exclude: vec![
            mask("card"),
            sqlly_core::MaskRule {
                pattern: "people.card".into(),
                scope: sqlly_core::RuleScope::TableDotColumn,
            },
        ],
    };
    case.overrides.insert("orders".into(), exempt);
    assert!(!case.html().contains("quartz-nine"));
    case.rules.enabled = false;
    assert!(!case.html().contains("quartz-nine"));

    // The same mask as a line in the query.
    let sql = format!("-- sqlly format: column=Card; mask=0/4\n{sql}");
    let case = Case::sql(&sql, columns, rows());
    let html = case.html();
    assert!(html.contains("West") && !html.contains("quartz-nine"));
}

#[test]
fn a_mask_line_of_a_table_cell_counts() {
    let table = json!({"input": "orders",
        "directives": ["-- sqlly format: column=note; mask=0/0"]});
    let case = Case::new(
        vec![
            cell(
                "orders",
                CellKind::Sql,
                "SELECT region, note FROM t",
                Value::Null,
            ),
            cell("table", CellKind::Table, "", table),
        ],
        vec![(
            "orders",
            output(
                &[("region", "text"), ("note", "text")],
                vec![vec![s("West"), s("private words")]],
            ),
        )],
    );
    let html = case.html();
    assert!(html.contains("West") && !html.contains("private words"));
}

#[test]
fn mask_formats_are_read_from_the_settings_file() {
    let text = json!({"columnOverrides": {
        "people.card": {"kind": "mask", "keepPrefix": 0},
        "total": {"kind": "number"},
    }})
    .to_string();
    let found = super::build::mask_formats(&text).expect("read");
    assert_eq!(found, ["people.card", "card"]);
    assert_eq!(super::build::mask_formats("{}"), Ok(vec![]));
    assert!(super::build::mask_formats("{").is_err());
}

#[test]
fn a_kpi_reads_the_column_the_app_reads() {
    // The first tile names no column: the first of the input. The second
    // draws its line from a column nothing else names.
    let kpi = json!({"input": "orders", "tiles": [
        {"label": "Top", "kpi": {"value": {"kind": "cell", "row": 0}}},
        {"label": "Line", "kpi": {
            "value": {"kind": "aggregate", "column": "pay", "aggregate": "sum"},
            "sparkline": {"time_column": "day", "value_column": "cost"}}},
    ]});
    let columns = &[
        ("n", "int8"),
        ("pay", "int8"),
        ("day", "date"),
        ("cost", "int8"),
    ];
    let row = |n| {
        vec![
            CellValue::I64(n),
            CellValue::I64(70),
            s("2026-01-01"),
            CellValue::I64(5),
        ]
    };
    let mut case = Case::new(
        vec![
            cell(
                "orders",
                CellKind::Sql,
                "SELECT n, pay, day, cost FROM t",
                Value::Null,
            ),
            cell("kpi", CellKind::Kpi, "", kpi),
        ],
        vec![("orders", output(columns, vec![row(41), row(1)]))],
    );
    let used = &case.spec.cells[0].columns;
    assert_eq!(used, &["n", "pay", "day", "cost"]);
    let report = case.build();
    let View::Kpis(tiles) = &report.items[0].view else {
        panic!("KPIs");
    };
    assert_eq!(tiles[0].block.value, Some(41.0));
    // One of them held back takes the whole cell with it.
    case.masks = vec!["cost".into()];
    assert_eq!(case.try_build(), Err(BuildError::Nothing));
}

#[test]
fn a_column_the_grid_hides_is_not_proposed() {
    let sql = "-- sqlly grid: freeze=1; hide=\"revenue\"\nSELECT region, revenue FROM t";
    let case = Case::sql(sql, SALES, sales());
    assert_eq!(case.spec.cells[0].columns, ["region"]);
}

#[test]
fn a_column_made_from_a_sensitive_parameter_stays_out() {
    let mut pin = ParameterDef::new("pin", ParamType::String);
    pin.sensitive = true;
    let columns = &[("region", "text"), ("v", "text")];
    let rows = || vec![vec![s("West"), s("8675309")]];
    let mut case = Case::sql("SELECT region, {{param.pin}} AS v FROM t", columns, rows());
    case.doc.parameters = vec![pin.clone()];
    // What a recorded run knows of it: nothing.
    let pin_value = |value| BTreeMap::from([("pin".to_string(), value)]);
    for value in [ParamValue::Null, ParamValue::Text("8675309".into())] {
        case.params.values = pin_value(value);
        assert_eq!(reasons(&case.build(), "v"), [HeldReason::Masked]);
        assert!(!case.html().contains("8675309"));
    }
    // Used only to pick rows, it holds nothing back.
    let sql = "SELECT region, revenue FROM t WHERE pin = {{param.pin}}";
    let mut case = Case::sql(sql, SALES, sales());
    case.doc.parameters = vec![pin];
    case.params.values = pin_value(ParamValue::Null);
    assert!(case.build().manifest.held.is_empty());
}

#[test]
fn a_kpi_with_its_own_caption_still_says_it_is_incomplete() {
    let kpi = json!({"input": "orders", "tiles": [
        {"label": "Revenue", "caption": "This year",
         "kpi": {"value": {"kind": "aggregate", "column": "revenue", "aggregate": "sum"},
                 "allow_incomplete": true}},
        {"label": "Region", "kpi": {"value": {"kind": "aggregate", "column": "region", "aggregate": "avg"}}}
    ]});
    let mut cut = output(SALES, sales());
    cut.completeness = Completeness::Truncated { cap: 2 };
    let case = Case::new(
        vec![
            cell(
                "orders",
                CellKind::Sql,
                "SELECT region, revenue FROM t",
                Value::Null,
            ),
            cell("kpi", CellKind::Kpi, "", kpi),
        ],
        vec![("orders", cut)],
    );
    let report = case.build();
    let View::Kpis(tiles) = &report.items[0].view else {
        panic!("KPIs first");
    };
    let caption = tiles[0].block.caption.as_deref().expect("a caption");
    assert!(caption.starts_with(&ReportLabels::english().kpi_incomplete));
    assert!(caption.ends_with("This year"));
    // The average of a text column cannot be computed, and that is said.
    assert_eq!(tiles.len(), 1);
    assert_eq!(reasons(&report, "Region"), [HeldReason::NoResult]);
}

#[test]
fn the_age_is_that_of_the_oldest_result_or_unknown() {
    let mut newer = output(SALES, sales());
    newer.provenance.extracted_at = Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).single();
    let cells = || {
        vec![
            cell(
                "a",
                CellKind::Sql,
                "SELECT region, revenue FROM t",
                Value::Null,
            ),
            cell(
                "b",
                CellKind::Sql,
                "SELECT region, revenue FROM u",
                Value::Null,
            ),
        ]
    };
    let case = Case::new(
        cells(),
        vec![("a", newer.clone()), ("b", output(SALES, sales()))],
    );
    assert!(case.html().contains("2026-01-02 03:04 UTC"));
    newer.provenance.extracted_at = None;
    let case = Case::new(cells(), vec![("a", newer), ("b", output(SALES, sales()))]);
    assert_eq!(case.build().as_of, None);
    assert!(case.html().contains("The age of this data is not known"));
}

#[test]
fn the_executive_layout_puts_kpis_first() {
    let kpi = json!({"input": "orders", "value": {"kind": "row_count"}});
    let mut case = Case::new(
        vec![
            cell("note", CellKind::Markdown, "Opening words", Value::Null),
            cell(
                "orders",
                CellKind::Sql,
                "SELECT region, revenue FROM t",
                Value::Null,
            ),
            cell("kpi", CellKind::Kpi, "", kpi),
        ],
        vec![("orders", output(SALES, sales()))],
    );
    let at = |html: &str, text: &str| html.find(text).expect("in the page");
    let html = case.html();
    assert!(at(&html, "class=\"kpi-value\"") < at(&html, "Opening words"));
    case.spec.layout = Layout::Document;
    let html = case.html();
    assert!(at(&html, "class=\"kpi-value\"") > at(&html, "Opening words"));
}

#[test]
fn settings_are_checked() {
    for good in [
        "https://app.example.com",
        "https://a.b:8443",
        "http://localhost:3000",
    ] {
        assert!(is_site(good), "{good}");
    }
    for bad in [
        "*",
        "https://*.example.com",
        "https://a.com/path",
        "http://a.com",
        "https://a.com; script-src *",
        "https://a.com 'unsafe-inline'",
        "https://",
        "javascript:x",
    ] {
        assert!(!is_site(bad), "{bad}");
    }
    let mut spec = PublishSpec {
        title: "T".into(),
        ..PublishSpec::default()
    };
    assert_eq!(PublishSpec::from_json(&spec.to_json()), Ok(spec.clone()));
    spec.brand.accent = Some("red;}body{display:none".into());
    assert!(matches!(spec.check(), Err(SpecError::Accent(_))));
    let file = sidecar(Path::new("reports").join("week.sqllynb").as_path());
    assert_eq!(file, Path::new("reports").join("week.sqllynb.publish.json"));
}

fn request() -> LiveRequest {
    let mut case = Case::sql(
        "SELECT region, revenue FROM t WHERE customer = :customer AND day > :since",
        SALES,
        sales(),
    );
    let mut secret = ParameterDef::new("secret", ParamType::String);
    secret.sensitive = true;
    secret.default = Some(json!("hunter2-default"));
    case.doc.parameters = vec![
        ParameterDef::new("customer", ParamType::Integer),
        ParameterDef::new("since", ParamType::Date),
        secret,
    ];
    case.spec.parameters = vec!["since".into(), "customer".into(), "secret".into()];
    case.spec.locked_parameters = vec!["customer".into()];
    let package = Package::new(
        &case.doc,
        &case.spec,
        &MaskingRules::default(),
        BTreeMap::new(),
        vec![],
    )
    .expect("a package");
    LiveRequest {
        package,
        values: BTreeMap::from([("since".into(), vec!["2026-01-01".into()])]),
        locked: BTreeMap::from([("customer".into(), "7".into())]),
        embedded: true,
        hidden: vec![],
        change: None,
        max_rows: None,
    }
}

#[test]
fn a_viewer_cannot_change_or_miss_what_the_site_fixed() {
    let good = request();
    let found = values(&good).expect("values");
    assert_eq!(found["customer"], ParamValue::Integer(7));

    let refused = |r: &LiveRequest, code: &str, name: &str| {
        assert_eq!(values(r), Err(LiveReply::refused(code, Some(name))));
    };
    let mut r = good.clone();
    r.values.insert("CUSTOMER".into(), vec!["8".into()]);
    refused(&r, refusal::BAD_VALUE, "CUSTOMER");
    let mut r = good.clone();
    r.locked.clear();
    refused(&r, refusal::NOT_LOCKED, "customer");
    let mut r = good.clone();
    r.locked.insert("custmer".into(), "7".into());
    refused(&r, refusal::NOT_LOCKED, "custmer");
    // Nothing is not a customer, and neither are two.
    for nothing in ["", " ", "null"] {
        let mut r = good.clone();
        r.package.notebook.parameters[0].ty = ParamType::String;
        r.locked.insert("customer".into(), nothing.into());
        refused(&r, refusal::NOT_LOCKED, "customer");
    }
    let mut r = good.clone();
    r.locked.insert("Customer".into(), "8".into());
    assert!(values(&r).is_err());
    // Neither can someone who opens the report by a link, without a token.
    let mut r = good.clone();
    r.embedded = false;
    r.locked.clear();
    r.values.insert("customer".into(), vec!["8".into()]);
    refused(&r, refusal::BAD_VALUE, "customer");
    let mut r = good.clone();
    r.values.insert("secret".into(), vec!["x".into()]);
    refused(&r, refusal::BAD_VALUE, "secret");
    let mut r = good.clone();
    r.values
        .insert("since".into(), vec!["2026-01-01' OR 1=1".into()]);
    refused(&r, refusal::BAD_VALUE, "since");

    let page = live_page(&good, &ResolvedParams::default(), ("Yes", "No"));
    let names: Vec<&str> = page.pickers.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["since"]);
    // The server asks for what is open, and an empty answer is the default.
    let form: Vec<&str> = good.package.form.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(form, ["since"]);
    let mut r = good.clone();
    r.values.insert("since".into(), vec![String::new()]);
    assert!(!values(&r).expect("values").contains_key("since"));
}

#[test]
fn a_package_leaves_secrets_and_saved_connections_behind() {
    let text = serde_json::to_string(&request().package).unwrap();
    assert!(!text.contains("hunter2-default"));
    assert_eq!(Package::from_json(&text), Ok(request().package));
    assert_eq!(Package::from_json("{}"), Err(PackageError::NotAPackage));
    assert_eq!(
        Package::from_json(&text.replacen("\"version\":1", "\"version\":9", 1)),
        Err(PackageError::Newer)
    );
    let mut writes = request().package;
    writes.notebook.cells[0].execution_policy.read_only = false;
    let text = serde_json::to_string(&writes).unwrap();
    assert_eq!(Package::from_json(&text), Err(PackageError::Writes(1)));
}

#[test]
fn a_package_leaves_the_rows_kept_in_the_notebook_behind() {
    let mut doc = request().package.notebook;
    let rows = json!([{"data": {"text/plain": "078-05-1120"}}]);
    doc.extra.insert("outputs".into(), rows.clone());
    doc.cells[0].extra.insert("outputs".into(), rows);
    let spec = request().package.spec;
    let package = Package::new(
        &doc,
        &spec,
        &MaskingRules::default(),
        BTreeMap::new(),
        vec![],
    )
    .expect("a package");
    let text = serde_json::to_string(&package).unwrap();
    assert!(!text.contains("078-05-1120"));
}

#[test]
fn only_what_both_sides_exempt_is_exempt() {
    let rule = |pattern: &str| sqlly_core::MaskRule {
        pattern: pattern.into(),
        scope: sqlly_core::RuleScope::ColumnName,
    };
    let author = MaskingOverrides {
        include: vec![rule("a")],
        exclude: vec![rule("x"), rule("y")],
    };
    let server = MaskingOverrides {
        include: vec![rule("b")],
        exclude: vec![rule("y")],
    };
    let both = super::live::both(Some(&author), &server);
    assert_eq!(both.include, [rule("a"), rule("b")]);
    assert_eq!(both.exclude, [rule("y")]);
    assert!(super::live::both(None, &server).exclude.is_empty());
}

#[test]
fn a_package_cannot_switch_the_servers_masking_off() {
    let own = MaskingRules {
        enabled: false,
        patterns: vec![mask("harmless")],
    };
    assert_eq!(super::live::rules(&own), MaskingRules::default());
    let on = MaskingRules {
        enabled: true,
        patterns: vec![mask("pay")],
    };
    let both = super::live::rules(&on);
    assert!(both.enabled && both.patterns.contains(&mask("pay")));
    assert!(both.patterns.len() > MaskingRules::default().patterns.len());
}

#[test]
fn a_chained_local_query_does_not_launder_a_masked_column() {
    let mut local = cell(
        "summary",
        CellKind::Sql,
        "SELECT ref AS harmless FROM {{people}}",
        json!({"target": "local"}),
    );
    local.name = Some("summary".into());
    let mut case = Case::new(
        vec![
            cell(
                "people",
                CellKind::Sql,
                "SELECT ssn AS ref FROM people_tbl",
                Value::Null,
            ),
            local,
            cell("note", CellKind::Markdown, "Hi", Value::Null),
        ],
        vec![
            (
                "people",
                output(&[("ref", "text")], vec![vec![s("078-05-1120")]]),
            ),
            (
                "summary",
                output(&[("harmless", "text")], vec![vec![s("078-05-1120")]]),
            ),
        ],
    );
    assert!(!case.html().contains("078-05-1120"));
    // The same table read by its plain name.
    case.doc.cells[1].source = "SELECT ref AS harmless FROM people".into();
    assert!(!case.html().contains("078-05-1120"));
    let shown = case.build().items;
    assert!(shown.iter().all(|i| matches!(i.view, View::Markdown(_))));
}

/// The app alone knows which rows a filter leaves, so every way out is closed:
/// the preview and the file come from `build`, the live report from a package.
#[test]
fn a_table_that_hides_rows_is_refused_everywhere() {
    let table = |spec: Value| {
        Case::new(
            vec![
                cell(
                    "orders",
                    CellKind::Sql,
                    "SELECT region, revenue FROM t",
                    Value::Null,
                ),
                cell("shown", CellKind::Table, "", spec),
                cell("note", CellKind::Markdown, "Hi", Value::Null),
            ],
            vec![("orders", output(SALES, sales()))],
        )
    };
    let refused = BuildError::HidesRows("shown".into());
    for spec in [
        json!({"input": "orders", "search": "West"}),
        json!({"input": "orders", "directives": ["-- sqlly grid: filter=region is West"]}),
        json!({"input": "orders", "directives": ["--sqlly GRID 1: freeze=1; Filter = revenue > 20"]}),
    ] {
        let mut case = table(spec.clone());
        // Not proposed, and neither are the rows of its query.
        let ids: Vec<&str> = case.spec.cells.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["note"], "{spec}");
        assert_eq!(reasons(&case.build(), "shown"), [HeldReason::HidesRows]);
        case.spec.cells.push(CellChoice {
            id: "shown".into(),
            columns: vec!["region".into()],
            takeaway: Takeaway::Off,
        });
        assert_eq!(case.try_build(), Err(refused.clone()), "{spec}");
        let package = |case: &Case| {
            Package::new(
                &case.doc,
                &case.spec,
                &MaskingRules::default(),
                BTreeMap::new(),
                vec![],
            )
        };
        assert_eq!(
            package(&case),
            Err(PackageError::Build(refused.clone())),
            "{spec}"
        );
        // A package made by other means is checked again on the server.
        case.doc.cells[1].collapsed = true;
        let mut made = package(&case).expect("nothing of it is shown");
        made.notebook.cells[1].collapsed = false;
        let text = serde_json::to_string(&made).unwrap();
        assert_eq!(
            Package::from_json(&text),
            Err(PackageError::Build(refused.clone()))
        );
    }
    for spec in [
        json!({"input": "orders", "search": "  "}),
        json!({"input": "orders", "directives": ["-- sqlly grid: hide=filter; freeze=1"]}),
    ] {
        assert!(table(spec).html().contains("West"));
    }
}

#[test]
fn a_query_with_a_filter_line_of_its_own_is_refused() {
    let sql = "-- sqlly grid: filter=region is West\nSELECT region, revenue FROM t";
    let mut case = Case::sql(sql, SALES, sales());
    assert!(case.spec.cells.is_empty());
    case.spec.cells.push(CellChoice {
        id: "orders".into(),
        columns: vec!["region".into()],
        takeaway: Takeaway::Off,
    });
    assert_eq!(
        case.try_build(),
        Err(BuildError::HidesRows("orders".into()))
    );
}

#[test]
fn a_directive_behind_other_text_on_its_line_counts() {
    let sql = "/* kept */ -- sqlly grid: filter=region is West\nSELECT region, revenue FROM t";
    assert!(Case::sql(sql, SALES, sales()).spec.cells.is_empty());
    let sql = "SELECT region, revenue FROM t -- sqlly format: column=revenue; mask=0/1";
    let report = Case::sql(sql, SALES, sales()).build();
    assert_eq!(reasons(&report, "revenue"), [HeldReason::Masked]);
}

#[test]
fn a_pivot_that_is_not_made_is_said() {
    let said = "not the pivot it asks for";
    for (line, pivot) in [
        ("-- sqlly view:pivot", true),
        ("\n  -- SQLLY view: Pivot", true),
        ("-- sqlly view: chart", false),
        ("-- a note\n-- sqlly view: pivot", false),
    ] {
        let sql = format!("{line}\nSELECT region, revenue FROM t");
        let case = Case::sql(&sql, SALES, sales());
        assert_eq!(case.build().manifest.cells[0].unpivoted, pivot, "{line}");
        assert_eq!(case.html().contains(said), pivot, "{line}");
    }
}

#[test]
fn a_sort_that_is_not_applied_is_said() {
    let said = "not sorted or grouped as in the notebook";
    let plain = Case::sql("SELECT region, revenue FROM t", SALES, sales());
    assert!(!plain.build().manifest.cells[0].unsorted);
    assert!(!plain.html().contains(said));
    for setting in ["sort=revenue desc", "group=region"] {
        let sql = format!("-- sqlly grid: {setting}\nSELECT region, revenue FROM t");
        let sorted = Case::sql(&sql, SALES, sales());
        assert!(sorted.build().manifest.cells[0].unsorted, "{setting}");
        assert!(sorted.html().contains(said), "{setting}");
    }
}
