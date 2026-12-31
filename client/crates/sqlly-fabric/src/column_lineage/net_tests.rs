//! Everyday code that an earlier version answered with "nothing depends on
//! it" and no note. Every case here must end in a row or a note.

use super::graph::ColumnGraph;
use super::impact::{Effect, Impact, coverage};
use super::testkit::{Lab, ask, id, into, labels};
use crate::model::ItemType;

/// What an answer must hold for a case to count as answered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Want {
    Breaks,
    Changes,
    /// Listed as code that may involve the column.
    Noted,
}
use Want::{Breaks, Changes, Noted};

pub fn got(i: &Impact) -> Option<Want> {
    if i.count(Effect::Breaks) > 0 {
        Some(Breaks)
    } else if i.count(Effect::Changes) > 0 {
        Some(Changes)
    } else if !i.open.is_empty() {
        Some(Noted)
    } else {
        None
    }
}

/// Runs every case and reports all that answer differently.
pub fn check(cases: &[(&str, Want)], graph: impl Fn(&str) -> ColumnGraph) {
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|(code, want)| {
            let i = ask(&graph(code), "dbo.orders", "Region");
            let got = got(&i);
            (got != Some(*want)).then(|| format!("{code}\n    wanted {want:?}, got {got:?}"))
        })
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {} wrong:\n{}",
        wrong.len(),
        cases.len(),
        wrong.join("\n")
    );
}

pub fn lake() -> Lab {
    Lab::new()
        .lakehouse("LH")
        .table("LH.dbo.orders", "id Region amt")
}

pub fn nb(cell: &str) -> ColumnGraph {
    lake().notebook("Nb", "LH", &[cell]).build()
}

pub fn wh(sql: &str) -> ColumnGraph {
    Lab::new()
        .warehouse("WH")
        .table("WH.dbo.orders", "id Region amt")
        .table("WH.dbo.tgt", "Region")
        .sql("WH", &[sql])
        .build()
}

// ---- Python --------------------------------------------------------------

#[test]
fn rows_pulled_into_python_keep_their_columns() {
    check(
        &[
            (
                "pdf = spark.table('orders').toPandas()\npdf['Region'].unique()",
                Breaks,
            ),
            (
                "pdf = spark.table('orders').toPandas()\nprint(pdf.Region)",
                Breaks,
            ),
            (
                "pdf = spark.table('orders').toPandas()\npdf.groupby('Region').sum()",
                Breaks,
            ),
            ("pdf = spark.table('orders').toPandas()\nshow(pdf)", Changes),
            (
                "rows = spark.table('orders').collect()\nfor r in rows:\n    print(r['Region'])",
                Breaks,
            ),
            (
                "x = [r.Region for r in spark.table('orders').collect()]",
                Breaks,
            ),
            ("x = spark.table('orders').first()['Region']", Breaks),
            ("x = spark.table('orders').head(5)[0].Region", Breaks),
            ("x = spark.table('orders').take(5)[0]['Region']", Breaks),
            (
                "spark.table('orders').rdd.map(lambda r: r['Region']).collect()",
                Breaks,
            ),
        ],
        nb,
    );
}

#[test]
fn python_shapes_without_a_reader_are_followed_or_noted() {
    check(
        &[
            (
                "cols = [c for c in ['id', 'Region']]\nspark.table('orders').select(*cols).show()",
                Breaks,
            ),
            (
                "f = lambda d: d.select('Region')\nf(spark.table('orders')).show()",
                Breaks,
            ),
            (
                "if (df := spark.table('orders')) is not None:\n    df.select('Region').show()",
                Breaks,
            ),
            (
                "class Load:\n    def run(self):\n        return spark.table('orders').select('Region')\n\nLoad().run()",
                Noted,
            ),
            (
                "df = spark.table('orders').select('Region'\nprint(1)",
                Noted,
            ),
            (
                "def f():\n    global df\n    df = spark.table('orders')\n\nf()\ndf.select('Region').show()",
                Breaks,
            ),
        ],
        nb,
    );
}

#[test]
fn a_session_made_by_hand_reads_like_the_given_one() {
    check(
        &[(
            "from pyspark.sql import SparkSession\nspark = SparkSession.builder.appName('x').getOrCreate()\nspark.table('orders').select('Region').show()",
            Breaks,
        )],
        nb,
    );
}

#[test]
fn a_notebook_that_writes_the_column_names_it() {
    check(
        &[
            (
                "from delta.tables import DeltaTable\nt = DeltaTable.forName(spark, 'orders')\nt.update(condition='id = 1', set={'Region': \"'x'\"})",
                Breaks,
            ),
            (
                "from delta.tables import DeltaTable\nt = DeltaTable.forName(spark, 'orders')\nt.alias('t').merge(spark.table('src').alias('s'), 't.id = s.id').whenNotMatchedInsert(values={'Region': 's.r'}).execute()",
                Breaks,
            ),
            (
                "spark.table('src').selectExpr('r as Region').write.mode('append').saveAsTable('orders')",
                Breaks,
            ),
            (
                "spark.table('src').write.mode('append').saveAsTable('orders')",
                Changes,
            ),
            // Item 20: the folder layout is made of the column.
            (
                "spark.table('src').write.mode('append').partitionBy('Region').saveAsTable('orders')",
                Breaks,
            ),
            ("spark.sql('OPTIMIZE orders ZORDER BY (Region)')", Breaks),
        ],
        nb,
    );
}

#[test]
fn libraries_that_read_delta_files_read_the_table() {
    let path = "/lakehouse/default/Tables/orders";
    let cases = [
        (format!("from deltalake import DeltaTable\ndf = DeltaTable('{path}').to_pandas()\ndf['Region']"), Breaks),
        (format!("import polars as pl\npl.read_delta('{path}').select('Region')"), Breaks),
        (format!("import pandas as pd\npd.read_parquet('{path}')['Region']"), Breaks),
        ("url = 'jdbc:sqlserver://h'\nspark.read.format('jdbc').option('url', url).option('query', 'SELECT Region FROM dbo.orders').load().show()".to_string(), Noted),
        ("import sempy.fabric as fabric\nfabric.evaluate_dax('Sales', \"EVALUATE VALUES(orders[Region])\")".to_string(), Noted),
    ];
    let cases: Vec<(&str, Want)> = cases.iter().map(|(c, w)| (c.as_str(), *w)).collect();
    check(&cases, nb);
}

#[test]
fn a_notebook_without_a_known_lakehouse_is_noted() {
    let none = "# Fabric notebook source\n\n# METADATA ********************\n\n# META {\n# META   \"dependencies\": {}\n# META }\n\n# CELL ********************\n\nspark.table('orders').select('Region').show()\n";
    let unknown = none.replace(
        "\"dependencies\": {}",
        "\"dependencies\": {\"lakehouse\": {\"default_lakehouse\": \"99999999-0000-4000-8000-000000000001\"}}",
    );
    check(&[(none, Noted), (unknown.as_str(), Noted)], |text| {
        lake()
            .item(ItemType::Notebook, "Nb")
            .def("Nb", &[("notebook-content.py", text)])
            .build()
    });
}

#[test]
fn a_jupyter_file_is_a_notebook() {
    let text = serde_json::json!({
        "cells": [
            {"cell_type": "markdown", "source": ["# Region report"]},
            {"cell_type": "code", "source": ["spark.table('orders')\\\n", "  .select('Region').show()"],
             "outputs": [{"text": ["Region\n", "Region\n"]}]},
        ],
        "metadata": {"dependencies": {"lakehouse": {"default_lakehouse": id("LH")}}},
        "nbformat": 4,
    });
    let g = lake()
        .item(ItemType::Notebook, "Nb")
        .def("Nb", &[("notebook-content.ipynb", &format!("{text:#}"))])
        .build();
    let i = ask(&g, "dbo.orders", "Region");
    assert_eq!(labels(&i, Effect::Breaks), ["Nb.cell 1"]);
    // The heading is a mention; what the cell printed is not code.
    assert_eq!(i.open.len(), 1, "{:?}", i.open);
}

// ---- T-SQL ---------------------------------------------------------------

#[test]
fn a_column_named_as_the_target_of_a_write_breaks() {
    check(
        &[
            (
                "CREATE PROCEDURE dbo.p AS INSERT INTO dbo.orders (id, Region) VALUES (1, 'x')",
                Breaks,
            ),
            (
                "CREATE PROCEDURE dbo.p AS INSERT INTO dbo.orders (id, Region) SELECT id, r FROM dbo.cust",
                Breaks,
            ),
            (
                "CREATE PROCEDURE dbo.p AS UPDATE dbo.orders SET Region = 'x'",
                Breaks,
            ),
            (
                "CREATE PROCEDURE dbo.p AS MERGE dbo.orders AS t USING dbo.cust AS s ON t.id = s.id WHEN NOT MATCHED THEN INSERT (id, Region) VALUES (s.id, s.r);",
                Breaks,
            ),
        ],
        wh,
    );
}

#[test]
fn every_way_to_define_or_change_code_is_read() {
    check(
        &[
            ("ALTER VIEW dbo.v AS SELECT Region FROM dbo.orders", Breaks),
            (
                "ALTER PROCEDURE dbo.v AS SELECT Region FROM dbo.orders",
                Breaks,
            ),
            (
                "CREATE VIEW dbo.v AS SELECT 1 AS a\nGO\nALTER VIEW dbo.v AS SELECT Region FROM dbo.orders",
                Breaks,
            ),
            (
                "EXEC('CREATE VIEW dbo.v AS SELECT 1 a')\nGO\nALTER VIEW dbo.v AS SELECT Region FROM dbo.orders",
                Breaks,
            ),
            (
                "CREATE MATERIALIZED VIEW dbo.mv AS SELECT Region FROM dbo.orders",
                Breaks,
            ),
            (
                "CREATE SECURITY POLICY dbo.pol ADD FILTER PREDICATE dbo.fnp(Region) ON dbo.orders WITH (STATE = ON)",
                Breaks,
            ),
            (
                "CREATE SYNONYM dbo.syn FOR dbo.orders\nGO\nCREATE VIEW dbo.a AS SELECT Region FROM dbo.syn",
                Breaks,
            ),
            (
                "CREATE TABLE dbo.o3 (id int, r varchar(10) REFERENCES dbo.orders(Region))",
                Breaks,
            ),
            ("INSERT INTO dbo.tgt SELECT Region FROM dbo.orders", Breaks),
            // It joins on whatever names the two share.
            (
                "CREATE VIEW dbo.v AS SELECT a.id FROM dbo.orders a NATURAL JOIN dbo.tgt b",
                Noted,
            ),
        ],
        wh,
    );
}

#[test]
fn the_later_definition_wins() {
    let g = wh(
        "CREATE VIEW dbo.v AS SELECT Region FROM dbo.orders\nGO\nALTER VIEW dbo.v AS SELECT id FROM dbo.orders",
    );
    assert_eq!(into(&g, "WH.dbo.v"), ["WH.dbo.orders.id > id identity"]);
}

#[test]
fn a_computed_column_reads_its_own_table() {
    let g = Lab::new()
        .warehouse("WH")
        .sql(
            "WH",
            &["CREATE TABLE dbo.orders (id int, Region varchar(10), up AS UPPER(Region))"],
        )
        .build();
    let i = ask(&g, "dbo.orders", "Region");
    assert_eq!(got(&i), Some(Breaks), "{i:?}");
}

#[test]
fn statements_that_only_name_a_column_name_it() {
    check(
        &[
            (
                "CREATE PROCEDURE dbo.p AS DELETE FROM dbo.orders OUTPUT deleted.Region WHERE id = 1",
                Breaks,
            ),
            (
                "CREATE PROCEDURE dbo.p AS UPDATE dbo.orders SET amt = 1 OUTPUT inserted.Region WHERE id = 1",
                Breaks,
            ),
            (
                "CREATE PROCEDURE dbo.p AS ALTER TABLE dbo.orders ALTER COLUMN Region varchar(20)",
                Breaks,
            ),
            (
                "CREATE PROCEDURE dbo.p AS CREATE INDEX ix ON dbo.orders (Region)",
                Breaks,
            ),
            (
                "CREATE PROCEDURE dbo.p AS CREATE STATISTICS st ON dbo.orders (Region)",
                Breaks,
            ),
            (
                "CREATE PROCEDURE dbo.p AS GRANT SELECT ON dbo.orders (Region) TO bob",
                Breaks,
            ),
        ],
        wh,
    );
}

// ---- pipelines -----------------------------------------------------------

fn pipeline(source: &str, sink: &str, translator: &str, after: &str) -> ColumnGraph {
    let end = |item: &str, table: &str| {
        format!(
            r#""datasetSettings": {{"linkedService": {{"properties": {{"typeProperties": {{"artifactId": "{}"}}}}}}, "typeProperties": {{"schema": "dbo", "table": "{table}"}}}}"#,
            id(item)
        )
    };
    let text = format!(
        r#"{{"properties": {{"activities": [{{"name": "C", "type": "Copy", "typeProperties": {{
            "source": {{"type": "LakehouseTableSource", {}{source}}},
            "sink": {{"type": "LakehouseTableSink", {}{sink}}}{translator}}}}}{after}]}}}}"#,
        end("LH", "raw"),
        end("LH", "orders"),
    );
    lake()
        .table("LH.dbo.raw", "id r amt")
        .item(ItemType::DataPipeline, "P")
        .def("P", &[("pipeline-content.json", &text)])
        .build()
}

#[test]
fn a_copy_names_the_columns_it_fills() {
    // The settings as Microsoft documents them for the copy activity.
    let map = r#", "translator": {"type": "TabularTranslator", "mappings": [{"source": {"name": "r"}, "sink": {"name": "Region"}}]}"#;
    let g = pipeline("", "", map, "");
    let i = ask(&g, "dbo.orders", "Region");
    assert_eq!(labels(&i, Effect::Breaks), ["P.C"]);
    let id = ask(&g, "dbo.orders", "amt");
    assert_eq!(id.count(Effect::Breaks), 0);

    let keys =
        r#", "writeBehavior": "upsert", "upsertSettings": {"useTempDB": true, "keys": ["Region"]}"#;
    let i = ask(&pipeline("", keys, "", ""), "dbo.orders", "Region");
    assert_eq!(got(&i), Some(Breaks), "upsert keys");

    let before = r#", "preCopyScript": "DELETE FROM dbo.orders WHERE Region = 'x'""#;
    let i = ask(&pipeline("", before, "", ""), "dbo.orders", "Region");
    assert_eq!(got(&i), Some(Breaks), "pre-copy script");

    let i = ask(&pipeline("", "", "", ""), "dbo.orders", "Region");
    assert_eq!(got(&i), Some(Changes), "no mapping");
}

#[test]
fn a_copy_names_columns_outside_its_mapping() {
    let added = r#", "additionalColumns": [{"name": "copy", "value": "$$COLUMN:r"}]"#;
    let i = ask(&pipeline(added, "", "", ""), "dbo.raw", "r");
    assert_eq!(got(&i), Some(Breaks), "additional column");
    let split = r#", "partitionOption": "DynamicRange", "partitionSettings": {"partitionColumnName": "r", "partitionUpperBound": "9", "partitionLowerBound": "1"}"#;
    let i = ask(&pipeline(split, "", "", ""), "dbo.raw", "r");
    assert_eq!(got(&i), Some(Breaks), "partition column");
}

#[test]
fn rows_a_lookup_gives_are_followed_into_expressions() {
    let lookup = format!(
        r#", {{"name": "L", "type": "Lookup", "typeProperties": {{"source": {{"type": "LakehouseTableSource"}}, "datasetSettings": {{"linkedService": {{"properties": {{"typeProperties": {{"artifactId": "{}"}}}}}}, "typeProperties": {{"schema": "dbo", "table": "raw"}}}}}}}},
        {{"name": "Each", "type": "ForEach", "typeProperties": {{"items": {{"value": "@activity('L').output.value", "type": "Expression"}}, "activities": [{{"name": "S", "type": "SetVariable", "typeProperties": {{"value": "@item().r"}}}}]}}}},
        {{"name": "One", "type": "SetVariable", "typeProperties": {{"value": "@activity('L').output.firstRow.amt"}}}}"#,
        id("LH")
    );
    let g = pipeline("", "", "", &lookup);
    assert_eq!(labels(&ask(&g, "dbo.raw", "r"), Effect::Breaks), ["P.S"]);
    assert_eq!(
        labels(&ask(&g, "dbo.raw", "amt"), Effect::Breaks),
        ["P.One"]
    );
}

#[test]
fn an_inactive_activity_and_a_script_nobody_can_place_are_noted() {
    let off = r#", {"name": "Off", "type": "Script", "state": "Inactive", "typeProperties": {"scripts": [{"type": "Query", "text": "SELECT r FROM dbo.raw"}]}}"#;
    let map = r#", "translator": {"type": "TabularTranslator", "mappings": [{"source": {"name": "id"}, "sink": {"name": "id"}}]}"#;
    let i = ask(&pipeline("", "", map, off), "dbo.raw", "r");
    assert_eq!(got(&i), Some(Noted));
}

// ---- semantic models and reports -----------------------------------------

const ORDERS: &str = "table Orders\n\tcolumn id\n\t\tsourceColumn: id\n\n\tcolumn 'Region Name'\n\t\tsourceColumn: Region\n\n\tcolumn Date\n\t\tsourceColumn: amt\n\n\tpartition Orders = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: orders\n\t\t\tschemaName: dbo\n\t\t\texpressionSource: Db\n";

fn model(parts: &[(&str, &str)], report: &[(&str, &str)]) -> ColumnGraph {
    let expression = format!(
        "expression Db = Sql.Database(\"x.datawarehouse.fabric.microsoft.com\", \"{}\")\n",
        id("LH")
    );
    let mut all = vec![
        ("definition/tables/Orders.tmdl", ORDERS),
        ("definition/expressions.tmdl", expression.as_str()),
    ];
    all.extend(parts);
    let mut lab = lake()
        .item(ItemType::SemanticModel, "Sales")
        .def("Sales", &all);
    if !report.is_empty() {
        lab = lab.item(ItemType::Report, "Rep").def("Rep", report);
    }
    lab.build()
}

fn role(text: &str) -> Vec<String> {
    let g = model(&[("definition/roles/R.tmdl", text)], &[]);
    labels(&ask(&g, "Sales.Orders", "Region Name"), Effect::Breaks)
}

#[test]
fn row_level_security_is_read_however_it_is_laid_out() {
    let long = "role RR\n\tmodelPermission: read\n\n\ttablePermission Orders =\n\t\t\tVAR u = USERNAME()\n\t\t\tRETURN [Region Name] = u\n";
    for text in [
        long.to_string(),
        long.replace('\n', "\r\n"),
        "role RR\n\ttablePermission Orders = ```\n\t\t\t[Region Name] = \"x\"\n\t\t\t```\n".into(),
        "role RR\n\ttablePermission Orders = [Region Name] = USERNAME()\n\nrole R2\n\ttablePermission Orders = [id] = 1\n".into(),
    ] {
        assert_eq!(role(&text), ["Sales.RR on Orders"], "{text}");
    }
}

#[test]
fn a_bare_date_and_a_name_that_is_also_text_are_columns() {
    let measure = |dax: &str| {
        let table = ORDERS.replace(
            "table Orders\n",
            &format!("table Orders\n\n\tmeasure m = {dax}\n"),
        );
        let expression = format!(
            "expression Db = Sql.Database(\"x.datawarehouse.fabric.microsoft.com\", \"{}\")\n",
            id("LH")
        );
        lake()
            .item(ItemType::SemanticModel, "Sales")
            .def(
                "Sales",
                &[
                    ("definition/tables/Orders.tmdl", table.as_str()),
                    ("definition/expressions.tmdl", expression.as_str()),
                ],
            )
            .build()
    };
    let g = measure("COUNTROWS(FILTER(Orders, [Date] > TODAY()))");
    assert_eq!(got(&ask(&g, "Sales.Orders", "Date")), Some(Breaks));
    // Whose [Date] this is cannot be told: CALENDAR gives one too.
    let g = measure("COUNTROWS(FILTER(CALENDAR(1, 2), [Date] > TODAY()))");
    assert_eq!(got(&ask(&g, "Sales.Orders", "Date")), Some(Noted));
    let g = measure("COUNTROWS(FILTER(Orders, [Region Name] = \"Region Name\"))");
    assert_ne!(got(&ask(&g, "Sales.Orders", "Region Name")), None);
}

#[test]
fn a_report_nobody_can_tie_to_a_model_still_names_its_fields() {
    let visual = r#"{"name": "v", "visual": {"visualType": "card", "q": {"Column": {"Expression": {"SourceRef": {"Entity": "Orders"}}, "Property": "Region Name"}}}}"#;
    let report = |pbir: &str| {
        model(
            &[],
            &[
                ("definition.pbir", pbir),
                ("definition/pages/p/visuals/v/visual.json", visual),
            ],
        )
    };
    let lost = report(
        r#"{"datasetReference": {"byConnection": {"connectionString": "Data Source=powerbi://api.powerbi.com/v1.0/myorg/Elsewhere;Initial Catalog=Other"}}}"#,
    );
    let i = ask(&lost, "Sales.Orders", "Region Name");
    assert_eq!(got(&i), Some(Noted));
    assert_eq!(i.open.len(), 1, "said once: {:?}", i.open);
    // The address people type names the workspace and the model.
    let named = report(
        r#"{"datasetReference": {"byConnection": {"connectionString": "Data Source=powerbi://api.powerbi.com/v1.0/myorg/Sales%20Dev;Initial Catalog=Sales"}}}"#,
    );
    let i = ask(&named, "Sales.Orders", "Region Name");
    assert_eq!(got(&i), Some(Breaks));
}

// ---- shortcuts and items that are not read -------------------------------

#[test]
fn a_shortcut_shows_another_items_tables() {
    let shortcuts = |text: &str| {
        lake()
            .lakehouse("Other")
            .def(
                "Other",
                &[
                    ("lakehouse.metadata.json", r#"{"defaultSchema": "dbo"}"#),
                    ("shortcuts.metadata.json", text),
                ],
            )
            .notebook(
                "Nb",
                "Other",
                &["spark.table('sales.orders').select('Region').show()"],
            )
            .build()
    };
    let target = |path: &str, name: &str, to: &str| {
        shortcuts(&format!(
            r#"[{{"name": "{name}", "path": "{path}", "target": {{"type": "OneLake", "oneLake": {{"itemId": "{}", "workspaceId": "{}", "path": "{to}"}}}}}}]"#,
            id("LH"),
            super::testkit::WS
        ))
    };
    // One table, and every table of a schema.
    for g in [
        target("/Tables/sales", "orders", "Tables/dbo/orders"),
        target("/Tables", "sales", "Tables/dbo"),
    ] {
        let i = ask(&g, "LH.dbo.orders", "Region");
        assert!(
            labels(&i, Effect::Breaks).iter().any(|l| l == "Nb.cell 1"),
            "{:?} {:?}",
            i.hits,
            i.open
        );
    }
    assert!(!shortcuts("[{").unknowns.is_empty(), "bad JSON");
}

#[test]
fn an_item_type_no_reader_knows_is_listed_and_searched() {
    let g = lake()
        .item(ItemType::from_api("KQLQueryset"), "Kql")
        .def(
            "Kql",
            &[("queryset.json", "{\n \"q\": \"orders | project Region\"}")],
        )
        .build();
    assert_eq!(coverage(&g).not_read.len(), 1);
    let i = ask(&g, "dbo.orders", "Region");
    assert_eq!(got(&i), Some(Noted));
    assert_eq!(
        (i.open[0].path.as_str(), i.open[0].line),
        ("queryset.json", 2)
    );
}

#[test]
fn code_that_is_not_there_to_read_is_noted() {
    let job = r#"{"executableFile": "main.jar"}"#;
    let g = lake()
        .item(ItemType::SparkJobDefinition, "Job")
        .def("Job", &[("SparkJobDefinitionV1.json", job)])
        .item(ItemType::from_api("Dataflow"), "Flow")
        .def("Flow", &[("mashup.pq", "garbage (((")])
        .build();
    let notes: Vec<(&str, &str)> = g
        .unknowns
        .iter()
        .map(|u| (u.reason.id(), g.processes[u.process as usize].name.as_str()))
        .collect();
    assert_eq!(
        notes,
        [("not_followed", "main.jar"), ("not_parsed", "mashup.pq")]
    );
}

// ---- the search itself ---------------------------------------------------

#[test]
fn a_mention_nothing_explains_is_listed_with_its_place() {
    let g = lake()
        .notebook("A", "LH", &["# drop Region some day\nprint('x')"])
        .build();
    let i = ask(&g, "dbo.orders", "Region");
    let rows: Vec<(&str, &str)> = i
        .open
        .iter()
        .map(|o| (o.reason.id(), o.subject.as_str()))
        .collect();
    assert_eq!(rows, [("only_in_comments", "# drop Region some day")]);
    assert!(i.open[0].path.ends_with(".py") && i.open[0].line > 1);
    // It is no break, and one that is followed is not listed again.
    assert_eq!(i.count(Effect::Breaks), 0);
    let i = ask(
        &nb("spark.table('orders').select('Region').show()"),
        "orders",
        "Region",
    );
    assert!(i.open.is_empty(), "{:?}", i.open);
}

#[test]
fn an_item_that_opens_the_table_and_shows_nothing_for_it_is_listed() {
    let g = nb("t = 'dbo.orders'\nopen_it(t)");
    let i = ask(&g, "dbo.orders", "Region");
    assert_eq!(got(&i), Some(Noted));
    assert_eq!(i.open[0].reason.id(), "table_mentioned");
}

#[test]
fn a_very_common_name_is_listed_once_per_item() {
    let cell = "print('id')\n".repeat(200);
    let g = lake()
        .notebook("A", "LH", &[&cell])
        .notebook("B", "LH", &["print('id')"])
        .build();
    let i = ask(&g, "dbo.orders", "id");
    assert_eq!(i.open.len(), 2, "{:?}", i.open);
}

#[test]
fn text_in_another_encoding_is_read_or_listed() {
    let utf16: Vec<u8> = std::iter::once(0xFEFFu16)
        .chain("CREATE VIEW dbo.v AS SELECT Region FROM dbo.orders".encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let lab = |bytes: &[u8]| {
        let mut lab = Lab::new()
            .warehouse("WH")
            .table("WH.dbo.orders", "id Region")
            .sql("WH", &["x"]);
        let part = &mut lab.defs[0].1.parts[0];
        part.bytes = bytes.to_vec();
        part.text = None;
        part.kind = crate::definition::PartKind::Binary;
        lab.build()
    };
    let i = ask(&lab(&utf16), "dbo.orders", "Region");
    assert_eq!(got(&i), Some(Breaks), "UTF-16");
    let latin = b"CREATE VIEW dbo.v AS SELECT Region, '\xe9' AS e FROM dbo.orders";
    let i = ask(&lab(latin), "dbo.orders", "Region");
    assert_eq!(got(&i), Some(Noted), "Latin-1");
    assert_eq!(i.coverage.not_read.len(), 1);
}

#[test]
fn a_byte_order_mark_does_not_hide_the_first_table() {
    let expression = format!(
        "expression Db = Sql.Database(\"x.datawarehouse.fabric.microsoft.com\", \"{}\")\n",
        id("LH")
    );
    let g = lake()
        .item(ItemType::SemanticModel, "Sales")
        .def(
            "Sales",
            &[
                (
                    "definition/tables/Orders.tmdl",
                    &format!("\u{feff}{ORDERS}"),
                ),
                ("definition/expressions.tmdl", &expression),
            ],
        )
        .build();
    let i = ask(&g, "LH.dbo.orders", "Region");
    assert_eq!(labels(&i, Effect::Breaks), ["Sales.Orders"]);
}

#[test]
fn a_long_chain_of_views_does_not_grow_with_its_square() {
    let answer = |depth: usize| {
        let mut sql = String::from("CREATE VIEW dbo.v0 AS SELECT Region FROM dbo.orders\n");
        for i in 1..depth {
            sql.push_str(&format!(
                "GO\nCREATE VIEW dbo.v{i} AS SELECT Region FROM dbo.v{}\n",
                i - 1
            ));
        }
        let i = ask(&wh(&sql), "dbo.orders", "Region");
        assert_eq!(i.count(Effect::Breaks), depth);
        super::export::impact_json(&i).to_string().len()
    };
    let (small, large) = (answer(60), answer(240));
    assert!(large < small * 6, "{small} then {large} bytes");
}
