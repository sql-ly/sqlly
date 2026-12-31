//! Notebooks, pipelines, dataflows, models, reports and OpenLineage events.

use super::graph::{Limits, UnknownReason};
use super::impact::{Effect, sources, target};
use super::testkit::{Lab, WS, ask, id, into, labels, links, unknowns};
use super::{export, impact};
use crate::model::ItemType;

fn lake() -> Lab {
    Lab::new()
        .lakehouse("Silver")
        .lakehouse("Bronze")
        .table("Silver.dbo.t", "id a b amt")
        .table("Silver.dbo.u", "id c d")
}

/// Links into `Silver.dbo.out`, and the unknowns, of one Python cell.
fn py(cell: &str) -> (Vec<String>, Vec<String>) {
    let g = lake().notebook("Nb", "Silver", &[cell]).build();
    (into(&g, "Silver.dbo.out"), unknowns(&g))
}

fn clean(cell: &str) -> Vec<String> {
    let (found, open) = py(cell);
    assert_eq!(open, Vec::<String>::new(), "{cell}");
    found
}

// ---- notebooks -----------------------------------------------------------

#[test]
fn a_dataframe_chain_is_followed_to_the_table_it_writes() {
    assert_eq!(
        clean(
            r#"from pyspark.sql import functions as F
df = spark.read.table("t")
out = (df.filter(F.col("b") == "x")
         .withColumn("big", F.upper(F.col("a")))
         .withColumnRenamed("amt", "amount")
         .select("id", "big", "amount"))
out.write.mode("overwrite").format("delta").saveAsTable("out")"#
        ),
        [
            "Silver.dbo.t.a > big transformation",
            "Silver.dbo.t.amt > amount identity",
            "Silver.dbo.t.b > (rows) filter",
            "Silver.dbo.t.id > id identity",
        ]
    );
}

#[test]
fn group_by_names_and_aliases_follow_spark() {
    assert_eq!(
        clean(
            r#"from pyspark.sql.functions import sum as total, col, count
spark.table("t").groupBy("a").agg(total("amt").alias("s"), count("*").alias("n")).write.saveAsTable("out")"#
        ),
        [
            "Silver.dbo.t.a > (rows) group_by",
            "Silver.dbo.t.a > a identity",
            "Silver.dbo.t.amt > s aggregation",
        ]
    );
    assert_eq!(
        clean(
            r#"spark.table("t").groupBy("a").sum("amt").select("sum(amt)").write.saveAsTable("out")"#
        ),
        [
            "Silver.dbo.t.a > (rows) group_by",
            "Silver.dbo.t.amt > sum(amt) aggregation"
        ]
    );
}

#[test]
fn joins_by_name_by_alias_and_by_dataframe() {
    let by_name = clean(
        r#"spark.table("t").join(spark.table("u"), "id", "left").select("id", "c").write.saveAsTable("out")"#,
    );
    assert_eq!(
        by_name,
        [
            "Silver.dbo.t.id > (rows) join",
            "Silver.dbo.t.id > id identity",
            "Silver.dbo.u.c > c identity",
            "Silver.dbo.u.id > (rows) join",
        ]
    );
    let by_alias = clean(
        r#"from pyspark.sql.functions import col
l = spark.table("t").alias("l")
r = spark.table("u").alias("r")
l.join(r, col("l.id") == col("r.id")).select(col("r.id").alias("rid"), "l.a").write.saveAsTable("out")"#,
    );
    assert!(
        by_alias.contains(&"Silver.dbo.u.id > rid identity".to_string()),
        "{by_alias:?}"
    );
    let by_frame = clean(
        r#"t = spark.table("t")
u = spark.table("u")
t.join(u, t.id == u["id"], "inner").select(u.id, t["a"]).write.saveAsTable("out")"#,
    );
    assert!(
        by_frame.contains(&"Silver.dbo.u.id > id identity".to_string()),
        "{by_frame:?}"
    );
    assert!(!by_frame.contains(&"Silver.dbo.t.id > id identity".to_string()));
}

#[test]
fn a_column_both_sides_have_is_ambiguous() {
    let (found, open) = py(r#"t = spark.table("t")
u = spark.table("u")
t.join(u, t.id == u.id).select("id").write.saveAsTable("out")"#);
    assert!(found.iter().all(|l| l.contains("(rows)")), "{found:?}");
    assert_eq!(open, ["ambiguous: id"]);
}

#[test]
fn spark_sql_temp_views_and_f_strings_of_constants() {
    let g = lake()
        .table("Silver.dbo.pair", "p q")
        .notebook(
            "Nb",
            "Silver",
            &[r#"schema = "dbo"
spark.table("t").select("id", "a").createOrReplaceTempView("v")
spark.sql(f"SELECT a AS z, id FROM v WHERE id > 1").write.insertInto(f"{schema}.pair")"#],
        )
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    // insertInto pairs by position, whatever the columns are called.
    assert_eq!(
        into(&g, "Silver.dbo.pair"),
        [
            "Silver.dbo.t.a > p identity",
            "Silver.dbo.t.id > (rows) filter",
            "Silver.dbo.t.id > q identity",
        ]
    );
}

#[test]
fn a_name_only_a_run_knows_is_unknown() {
    let (found, open) = py(r#"table = notebookutils.widgets.get("t")
df = spark.read.table(table)
df.select("a").write.saveAsTable("out")
spark.sql(f"INSERT INTO out SELECT amt FROM {table}")"#);
    assert_eq!(found, Vec::<String>::new());
    assert!(open.iter().all(|u| u.starts_with("dynamic")), "{open:?}");
    assert_eq!(open.len(), 2, "{open:?}");
}

#[test]
fn a_parameters_cell_can_be_overridden() {
    let text = "# Fabric notebook source\n\n# PARAMETERS CELL ********************\n\ntable = \"t\"\n\n# CELL ********************\n\nspark.table(table).write.saveAsTable(\"out\")\n";
    let g = lake()
        .item(ItemType::Notebook, "Nb")
        .def("Nb", &[("notebook-content.py", text)])
        .build();
    assert_eq!(links(&g), Vec::<String>::new());
    assert!(!g.unknowns.is_empty());
}

#[test]
fn unknown_calls_and_functions_never_become_links() {
    for cell in [
        r#"out = my_lib.clean(spark.table("t"))
out.write.saveAsTable("out")"#,
        r#"spark.table("t").toPandas().to_x().write.saveAsTable("out")"#,
        r#"spark.table("t").mapInPandas(f, "x int").write.saveAsTable("out")"#,
        r#"cols = [c for c in spark.table("t").columns if c != "a"]
spark.table("t").select(cols).write.saveAsTable("out")"#,
    ] {
        let (found, open) = py(cell);
        assert_eq!(found, Vec::<String>::new(), "{cell}");
        assert!(!open.is_empty(), "{cell}");
    }
}

#[test]
fn branches_agree_or_the_value_is_unknown() {
    let (found, _) = py(r#"if x:
    df = spark.table("t").select("a")
else:
    df = spark.table("t").select("b").withColumnRenamed("b", "a")
df.write.saveAsTable("out")"#);
    assert_eq!(
        found,
        ["Silver.dbo.t.a > a identity", "Silver.dbo.t.b > a identity"]
    );
    let (found, open) = py(r#"if x:
    df = spark.table("t")
else:
    df = spark.table("u")
df.write.saveAsTable("out")"#);
    assert_eq!(found, Vec::<String>::new());
    assert_eq!(open.len(), 1);
}

#[test]
fn loops_over_a_written_list_and_plain_functions_are_followed() {
    let g = lake()
        .notebook(
            "Nb",
            "Silver",
            &[r#"def load(name, target="x"):
    df = spark.read.format("delta").load(f"Tables/{name}")
    df.select("id").write.format("delta").save(f"Tables/{target}")

for src in ["t", "u"]:
    load(src, target=src + "_copy")"#],
        )
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(
        links(&g),
        [
            "Silver.dbo.t.id > Silver.dbo.t_copy.id identity parsed",
            "Silver.dbo.u.id > Silver.dbo.u_copy.id identity parsed",
        ]
    );
}

#[test]
fn delta_merge_reads_conditions_and_both_clauses() {
    let found = clean(
        r#"from delta.tables import DeltaTable
target = DeltaTable.forName(spark, "out")
(target.alias("o")
  .merge(spark.table("t").alias("s"), "o.k = s.id")
  .whenMatchedUpdate(set={"v": "coalesce(s.a, s.b)"})
  .whenNotMatchedInsert(values={"k": "s.id", "v": "s.a"})
  .execute())"#,
    );
    for want in [
        "Silver.dbo.t.a > v transformation",
        "Silver.dbo.t.b > v transformation",
        "Silver.dbo.t.id > k identity",
        "Silver.dbo.t.id > (rows) join",
    ] {
        assert!(found.iter().any(|l| l == want), "{want} in {found:#?}");
    }
}

#[test]
fn magic_cells_switch_language_and_keep_lines() {
    let text = "# Fabric notebook source\n\n# CELL ********************\n\n# MAGIC %%sql\n# MAGIC CREATE OR REPLACE TABLE out AS\n# MAGIC SELECT a FROM t\n\n# CELL ********************\n\n%%configure -f\n{ \"x\": 1 }\n\n# CELL ********************\n\n%%spark\nval x = spark.table(\"t\")\n";
    let g = lake()
        .item(ItemType::Notebook, "Nb")
        .def(
            "Nb",
            &[(
                "notebook-content.py",
                &text.replace(
                    "# Fabric notebook source\n",
                    &format!("# Fabric notebook source\n\n# METADATA ********************\n\n# META {{\"dependencies\": {{\"lakehouse\": {{\"default_lakehouse\": \"{}\"}}}}}}\n", id("Silver")),
                ),
            )],
        )
        .build();
    assert_eq!(
        links(&g),
        ["Silver.dbo.t.a > Silver.dbo.out.a identity parsed"]
    );
    assert_eq!(g.edges[0].line, 10);
    // Scala is not read, and says so.
    assert_eq!(g.unknowns.len(), 1);
    assert_eq!(g.unknowns[0].reason, UnknownReason::NotFollowed);
}

#[test]
fn a_notebook_without_a_lakehouse_does_not_guess_one() {
    let g = lake()
        .item(ItemType::Notebook, "Nb")
        .def("Nb", &[("notebook-content.py", "# Fabric notebook source\n\n# CELL ********************\n\nspark.table(\"t\").write.saveAsTable(\"out\")\n")])
        .build();
    assert_eq!(links(&g), Vec::<String>::new());
    assert!(!g.unknowns.is_empty());
}

#[test]
fn a_very_long_chain_does_not_exhaust_the_stack() {
    let mut cell = String::from("df = spark.table(\"t\")");
    for i in 0..1500 {
        cell.push_str(&format!(".withColumnRenamed(\"c{i}\", \"c{}\")", i + 1));
    }
    cell.push_str("\ndf.write.saveAsTable(\"out\")");
    py(&cell);
    let sum = format!(
        "df = spark.table(\"t\").withColumn(\"z\", {})\ndf.write.saveAsTable(\"out\")",
        vec!["col(\"a\")"; 20_000].join(" + ")
    );
    py(&sum);
}

// ---- pipelines and copy jobs ---------------------------------------------

fn copy_activity(extra: &str) -> String {
    let store = |item: &str, table: &str| {
        format!(
            r#""datasetSettings": {{ "type": "LakehouseTable", "typeProperties": {{ "schema": "dbo", "table": "{table}" }}, "linkedService": {{ "properties": {{ "type": "Lakehouse", "typeProperties": {{ "workspaceId": "{WS}", "artifactId": "{}", "rootFolder": "Tables" }} }} }} }}"#,
            id(item)
        )
    };
    format!(
        r#"{{"properties": {{"activities": [{{"name": "Each", "type": "ForEach", "typeProperties": {{"activities": [
  {{"name": "Copy it", "type": "Copy", "typeProperties": {{
    "source": {{ "type": "LakehouseTableSource", {} }},
    "sink": {{ "type": "LakehouseTableSink", {} }}{extra}
  }} }}]}} }}]}} }}"#,
        store("Silver", "t"),
        store("Bronze", "out")
    )
}

fn pipeline(json: &str) -> super::graph::ColumnGraph {
    lake()
        .item(ItemType::DataPipeline, "Load")
        .def("Load", &[("pipeline-content.json", json)])
        .build()
}

#[test]
fn a_copy_mapping_is_declared_and_a_missing_one_is_only_names() {
    let g = pipeline(&copy_activity(
        r#", "translator": {"type": "TabularTranslator", "mappings": [{"source": {"name": "amt"}, "sink": {"name": "total"}}]}"#,
    ));
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(
        links(&g),
        ["Silver.dbo.t.amt > Bronze.dbo.out.total identity declared"]
    );
    assert_eq!(g.processes[0].name, "Copy it");
    let g = pipeline(&copy_activity(""));
    assert!(links(&g).iter().all(|l| l.ends_with("name_match")));
    assert_eq!(links(&g).len(), 4);
    // Name matches never count as impact.
    let i = ask(&g, "Silver.dbo.t", "amt");
    assert_eq!(i.hits.len(), 0);
    assert_eq!(i.possible.len(), 1);
    let g = pipeline(&copy_activity(
        r#", "translator": "@pipeline().parameters.map""#,
    ));
    assert_eq!(links(&g), Vec::<String>::new());
    assert_eq!(g.unknowns[0].reason, UnknownReason::Dynamic);
}

#[test]
fn scripts_procedures_and_notebooks_a_pipeline_runs() {
    let json = format!(
        r#"{{"properties": {{"activities": [
  {{"name": "S", "type": "Script", "linkedService": {{"properties": {{"typeProperties": {{"artifactId": "{wh}"}}}}}}, "typeProperties": {{"scripts": [{{"type": "NonQuery", "text": "INSERT INTO dbo.x (k) SELECT a FROM Silver.dbo.t"}}]}}}},
  {{"name": "P", "type": "SqlServerStoredProcedure", "linkedService": {{"properties": {{"typeProperties": {{"artifactId": "{wh}"}}}}}}, "typeProperties": {{"storedProcedureName": "[dbo].[load]"}}}},
  {{"name": "N", "type": "TridentNotebook", "typeProperties": {{"notebookId": "{nb}"}}}},
  {{"name": "D", "type": "TridentNotebook", "typeProperties": {{"notebookId": {{"value": "@item().id", "type": "Expression"}}}}}}
]}}}}"#,
        wh = id("Wh"),
        nb = id("Nb")
    );
    let g = lake()
        .warehouse("Wh")
        .sql(
            "Wh",
            &["CREATE PROC dbo.load AS INSERT INTO dbo.y (k) SELECT b FROM Silver.dbo.t"],
        )
        .notebook(
            "Nb",
            "Silver",
            &[r#"spark.table("t").select("amt").write.saveAsTable("out")"#],
        )
        .item(ItemType::DataPipeline, "Load")
        .def("Load", &[("pipeline-content.json", &json)])
        .build();
    assert_eq!(into(&g, "Wh.dbo.x"), ["Silver.dbo.t.a > k identity"]);
    assert_eq!(g.calls.len(), 2);
    assert_eq!(unknowns(&g), ["dynamic: @item().id"]);
    assert_eq!(
        labels(&ask(&g, "Silver.dbo.t", "b"), Effect::Breaks),
        ["Wh.dbo.load", "Load.P"]
    );
    assert_eq!(
        labels(&ask(&g, "Silver.dbo.t", "amt"), Effect::Breaks),
        ["Nb.cell 1", "Load.N"]
    );
}

#[test]
fn a_copy_job_names_its_destination_columns() {
    let end = |item: &str| {
        format!(
            r#"{{"type": "LakehouseTable", "connectionSettings": {{"type": "Lakehouse", "typeProperties": {{"workspaceId": "{WS}", "artifactId": "{}", "rootFolder": "Tables"}}}}}}"#,
            id(item)
        )
    };
    let json = format!(
        r#"{{"properties": {{"jobMode": "Batch", "source": {}, "destination": {}}},
 "activities": [{{"id": "1", "properties": {{
   "source": {{"datasetSettings": {{"schema": "dbo", "table": "t"}}}},
   "destination": {{"writeBehavior": "Append", "datasetSettings": {{"table": "out"}}}},
   "translator": {{"type": "TabularTranslator", "mappings": [{{"source": {{"name": "a", "type": "String"}}, "destination": {{"name": "A1"}}}}]}} }} }}]}}"#,
        end("Silver"),
        end("Bronze")
    );
    let g = lake()
        .item(ItemType::CopyJob, "Cj")
        .def("Cj", &[("copyjob-content.json", &json)])
        .build();
    assert_eq!(
        links(&g),
        ["Silver.dbo.t.a > Bronze.dbo.out.A1 identity declared"]
    );
}

// ---- dataflows -----------------------------------------------------------

fn dataflow(body: &str, attribute: &str) -> super::graph::ColumnGraph {
    let text = format!(
        "[StagingDefinition = [Kind = \"FastCopy\"]]\nsection Section1;\n{attribute}\nshared orders = {body};\n\nshared orders_DataDestination = let\n  Pattern = Lakehouse.Contents([CreateNavigationProperties = false, EnableFolding = false]),\n  Navigation_1 = Pattern{{[workspaceId = \"{WS}\"]}}[Data],\n  Navigation_2 = Navigation_1{{[lakehouseId = \"{}\"]}}[Data],\n  TableNavigation = Navigation_2{{[Id = \"out\", ItemKind = \"Table\"]}}?[Data]?\nin\n  TableNavigation;\n",
        id("Bronze")
    );
    lake()
        .item(ItemType::Dataflow, "Df")
        .def("Df", &[("mashup.pq", &text)])
        .build()
}

fn m_source() -> String {
    format!(
        "Source = Lakehouse.Contents(null),\n  Ws = Source{{[workspaceId = \"{WS}\"]}}[Data],\n  Lh = Ws{{[lakehouseId = \"{}\"]}}[Data],\n  T = Lh{{[Id = \"t\", ItemKind = \"Table\"]}}[Data]",
        id("Silver")
    )
}

const MANUAL: &str = r#"[DataDestinations = {[Definition = [Kind = "Reference", QueryName = "orders_DataDestination", IsNewTarget = true], Settings = [Kind = "Manual", AllowCreation = true, ColumnSettings = [Mappings = {[SourceColumnName = "total", DestinationColumnName = "Total"]}], UpdateMethod = [Kind = "Replace"]]]}]"#;

#[test]
fn a_dataflow_is_followed_from_source_to_destination() {
    let g = dataflow(
        &format!(
            "let\n  {},\n  #\"Kept rows\" = Table.SelectRows(T, each [b] = \"x\" and [id] > 1),\n  #\"Renamed columns\" = Table.RenameColumns(#\"Kept rows\", {{{{\"amt\", \"total\"}}}}),\n  Typed = Table.TransformColumnTypes(#\"Renamed columns\", {{{{\"total\", type number}}}}),\n  Added = Table.AddColumn(Typed, \"label\", each Text.Upper([a]) & \"-\", type text),\n  Out = Table.SelectColumns(Added, {{\"total\", \"label\"}})\nin\n  Out",
            m_source()
        ),
        MANUAL,
    );
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(
        links(&g),
        [
            "Df.orders.total > Bronze.dbo.out.Total identity declared",
            "Silver.dbo.t.a > Df.orders.label transformation parsed",
            "Silver.dbo.t.amt > Df.orders.total identity parsed",
            "Silver.dbo.t.b > Df.orders.(rows) filter parsed",
            "Silver.dbo.t.id > Df.orders.(rows) filter parsed",
        ]
    );
    // The load fails as a job; the query itself breaks.
    let i = ask(&g, "Silver.dbo.t", "amt");
    assert_eq!(labels(&i, Effect::Breaks), ["Df.orders", "Df.orders"]);
}

#[test]
fn groups_and_joins_in_m() {
    let g = dataflow(
        &format!(
            "let\n  {},\n  U = Lh{{[Id = \"u\", ItemKind = \"Table\"]}}[Data],\n  J = Table.NestedJoin(T, {{\"id\"}}, U, {{\"id\"}}, \"u\", JoinKind.LeftOuter),\n  E = Table.ExpandTableColumn(J, \"u\", {{\"c\"}}, {{\"u.c\"}}),\n  G = Table.Group(E, {{\"u.c\"}}, {{{{\"total\", each List.Sum([amt]), type nullable number}}}})\nin\n  G",
            m_source()
        ),
        "",
    );
    assert_eq!(unknowns(&g), Vec::<String>::new());
    let found = into(&g, "Df.orders");
    for want in [
        "Silver.dbo.t.amt > total aggregation",
        "Silver.dbo.u.c > u.c identity",
        "Silver.dbo.u.id > (rows) join",
    ] {
        assert!(found.iter().any(|l| l == want), "{want} in {found:#?}");
    }
}

#[test]
fn a_step_m_reading_does_not_know_stops_there() {
    let g = dataflow(
        &format!(
            "let\n  {},\n  P = Table.Pivot(T, List.Distinct(T[a]), \"a\", \"amt\")\nin\n  P",
            m_source()
        ),
        "",
    );
    assert!(links(&g).is_empty(), "{:?}", links(&g));
    assert_eq!(g.unknowns.len(), 1);
    assert!(g.unknowns[0].subject.starts_with("Table.Pivot"));
    let i = ask(&g, "Silver.dbo.t", "amt");
    assert_eq!(i.open.len(), 1, "{:?}", i.open);
}

#[test]
fn a_native_query_keeps_its_line_comments() {
    let g = dataflow(
        &format!(
            "let\n  Source = Sql.Database(\"x.datawarehouse.fabric.microsoft.com\", \"{}\"),\n  Q = Value.NativeQuery(Source, \"SELECT a -- the name#(lf), amt AS total FROM dbo.t\", null, [EnableFolding = true])\nin\n  Q",
            id("Silver")
        ),
        "",
    );
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(
        into(&g, "Df.orders"),
        [
            "Silver.dbo.t.a > a identity",
            "Silver.dbo.t.amt > total identity"
        ]
    );
}

// ---- semantic models and reports -----------------------------------------

const TABLE: &str = "table Customer\n\n\tmeasure Total = SUM(Customer[Amount])\n\n\tmeasure 'Two Lines' =\n\t\t\tVAR x = [Total] // [Nope]\n\t\t\tRETURN DIVIDE(x, CALCULATE([Total], Customer[Name] <> \"[Amount]\"))\n\t\tformatString: 0\n\n\tcolumn Name\n\t\tdataType: string\n\t\tsourceColumn: a\n\n\tcolumn Amount\n\t\tdataType: decimal\n\t\tsourceColumn: amt\n\t\tsortByColumn: Name\n\n\tcolumn Flag = IF([Amount] > 1, \"y\", \"n\")\n\n\thierarchy H\n\n\t\tlevel L\n\t\t\tcolumn: Name\n\n\tpartition Customer = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: t\n\t\t\tschemaName: dbo\n\t\t\texpressionSource: DatabaseQuery\n";

fn model(table: &str, report: &[(&str, &str)]) -> super::graph::ColumnGraph {
    let expressions = format!(
        "expression DatabaseQuery =\n\t\tlet\n\t\t\tdatabase = Sql.Database(\"x.datawarehouse.fabric.microsoft.com\", \"{}\")\n\t\tin\n\t\t\tdatabase\n\tlineageTag: abc\n",
        id("SilverEp")
    );
    let own = pbir();
    let bound = [("definition.pbir", own.as_str())];
    let role = "role Region\n\tmodelPermission: read\n\n\ttablePermission Customer = [Name] = USERNAME()\n";
    let mut lab = lake()
        // The endpoint shares the lakehouse's name.
        .item(ItemType::SqlEndpoint, "SilverEp");
    if let Some(i) = lab.items.last_mut() {
        i.display_name = "Silver".into();
    }
    lab.item(ItemType::SemanticModel, "Sales")
        .def(
            "Sales",
            &[
                ("definition/tables/Customer.tmdl", table),
                ("definition/expressions.tmdl", &expressions),
                ("definition/roles/Region.tmdl", role),
            ],
        )
        .item(ItemType::Report, "Rep")
        .def("Rep", if report.is_empty() { &bound } else { report })
        .build()
}

fn pbir() -> String {
    format!(
        r#"{{"version": "4.0", "datasetReference": {{"byConnection": {{"connectionString": "Data Source=x;semanticmodelid={}"}}}}}}"#,
        id("Sales")
    )
}

#[test]
fn a_renamed_direct_lake_table_is_matched_by_its_source() {
    let g = model(TABLE, &[]);
    assert_eq!(unknowns(&g), Vec::<String>::new());
    let found = links(&g);
    for want in [
        "Silver.dbo.t.a > Sales.Customer.Name identity declared",
        "Silver.dbo.t.amt > Sales.Customer.Amount identity declared",
        "Sales.Customer.Amount > Sales.Customer.[Total] aggregation parsed",
        "Sales.Customer.[Total] > Sales.Customer.[Two Lines] transformation parsed",
        "Sales.Customer.Name > Sales.Customer.[Two Lines] transformation parsed",
        "Sales.Customer.Amount > Sales.Customer.Flag transformation parsed",
        "Sales.Customer.Name > Sales.Customer.Amount sort declared",
        "Sales.Customer.Name > Sales.Customer.Region filter parsed",
    ] {
        assert!(found.iter().any(|l| l == want), "{want} in {found:#?}");
    }
    assert!(
        !found
            .iter()
            .any(|l| l.contains("Amount > Sales.Customer.[Two Lines]"))
    );
}

#[test]
fn a_dax_name_the_model_does_not_hold_is_unknown() {
    let g = model(
        &TABLE.replace(
            "SUM(Customer[Amount])",
            "SUM(Customer[Gone]) + [Nowhere] + SUMX(ADDCOLUMNS(Customer, \"Rate\", 1), [Rate])",
        ),
        &[],
    );
    assert_eq!(
        unknowns(&g),
        [
            "column_not_found: Customer[Gone]",
            "column_not_found: [Nowhere]"
        ]
    );
}

#[test]
fn filters_sorts_and_hierarchies_bind_visuals_too() {
    let visual = r#"{"name": "v1", "visual": {"visualType": "card", "query": {"queryState": {"Values": {"projections": [{"field": {"Measure": {"Expression": {"SourceRef": {"Entity": "Customer"}}, "Property": "Total"}}}]}}}},
 "filterConfig": {"filters": [{"field": {"Column": {"Expression": {"SourceRef": {"Entity": "Customer"}}, "Property": "Flag"}}}]}}"#;
    let level = r#"{"name": "v2", "visual": {"visualType": "slicer", "query": {"x": {"HierarchyLevel": {"Expression": {"Hierarchy": {"Expression": {"SourceRef": {"Entity": "Customer"}}, "Hierarchy": "H"}}, "Level": "L"}}}}}"#;
    let gone = r#"{"name": "v3", "visual": {"visualType": "table", "query": {"x": {"Column": {"Expression": {"SourceRef": {"Entity": "Customer"}}, "Property": "Dropped"}}}}}"#;
    let g = model(
        TABLE,
        &[
            ("definition.pbir", &pbir()),
            (
                "definition/pages/p1/page.json",
                r#"{"name": "p1", "displayName": "Overview"}"#,
            ),
            ("definition/pages/p1/visuals/v1/visual.json", visual),
            ("definition/pages/p1/visuals/v2/visual.json", level),
            ("definition/pages/p1/visuals/v3/visual.json", gone),
        ],
    );
    assert_eq!(unknowns(&g), ["column_not_found: Customer[Dropped]"]);
    let a = ask(&g, "Silver.dbo.t", "a");
    assert!(
        labels(&a, Effect::Breaks).contains(&"Rep.Overview.slicer v2".to_string()),
        "{:#?}",
        labels(&a, Effect::Breaks)
    );
    let amt = ask(&g, "Silver.dbo.t", "amt");
    let broken = labels(&amt, Effect::Breaks);
    for want in [
        "Sales.Customer",
        "Sales.Customer[Total]",
        "Sales.Customer[Two Lines]",
        "Sales.Customer[Flag]",
        "Rep.Overview.card v1",
    ] {
        assert!(broken.iter().any(|l| l == want), "{want} in {broken:#?}");
    }
    // The weakest link decides: DAX was read, not declared.
    let card = amt
        .hits
        .iter()
        .find(|h| h.label.ends_with("card v1"))
        .expect("card");
    assert_eq!(card.evidence.id(), "parsed");
    assert!(card.steps.len() >= 2);
}

#[test]
fn a_report_on_a_model_that_was_not_read_says_so() {
    let visual = r#"{"name": "v1", "visual": {"visualType": "card", "q": {"Column": {"Expression": {"SourceRef": {"Entity": "Customer"}}, "Property": "Total"}}}}"#;
    let g = Lab::new()
        .item(ItemType::Report, "Rep")
        .def(
            "Rep",
            &[
                (
                    "definition.pbir",
                    r#"{"datasetReference": {"byPath": {"path": "../Other.SemanticModel"}}}"#,
                ),
                ("definition/pages/p/visuals/v/visual.json", visual),
            ],
        )
        .build();
    assert_eq!(unknowns(&g), ["outside_source: ../Other.SemanticModel"]);
    assert!(g.unknowns[0].mentions.contains("total"));
}

#[test]
fn a_model_bim_and_a_legacy_report_are_read() {
    let bim = format!(
        r#"{{"model": {{"expressions": [{{"name": "Q", "expression": ["let d = Sql.Database(\"h.fabric.x\", \"{}\")", "in d"]}}], "tables": [{{"name": "C", "columns": [{{"name": "Amount", "sourceColumn": "amt"}}], "measures": [{{"name": "M", "expression": ["SUM(", "C[Amount])"]}}], "partitions": [{{"name": "p", "source": {{"type": "entity", "entityName": "t", "schemaName": "dbo", "expressionSource": "Q"}}}}]}}]}}}}"#,
        id("Silver")
    );
    let config = serde_json::json!({"name": "vz", "singleVisual": {"visualType": "card", "prototypeQuery": {"From": [{"Name": "c", "Entity": "C"}], "Select": [{"Measure": {"Expression": {"SourceRef": {"Source": "c"}}, "Property": "M"}}]}}});
    let report = serde_json::json!({"sections": [{"displayName": "One", "visualContainers": [{"config": config.to_string()}]}]});
    let g = lake()
        .item(ItemType::SemanticModel, "Sales")
        .def("Sales", &[("model.bim", &bim)])
        .item(ItemType::Report, "Rep")
        .def(
            "Rep",
            &[
                ("definition.pbir", &pbir()),
                ("report.json", &report.to_string()),
            ],
        )
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert!(labels(&ask(&g, "t", "amt"), Effect::Breaks).contains(&"Rep.One.card vz".to_string()));
}

#[test]
fn an_import_partition_is_read_as_m() {
    let table = TABLE.replace("partition Customer = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: t\n\t\t\tschemaName: dbo\n\t\t\texpressionSource: DatabaseQuery\n",
        "partition Customer = m\n\t\tmode: import\n\t\tsource =\n\t\t\t\tlet\n\t\t\t\t\tdb = DatabaseQuery,\n\t\t\t\t\tt = db{[Schema=\"dbo\",Item=\"t\"]}[Data]\n\t\t\t\tin\n\t\t\t\t\tt\n");
    let g = model(&table, &[]);
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert!(
        links(&g).contains(&"Silver.dbo.t.a > Sales.Customer.Name identity parsed".to_string()),
        "{:#?}",
        links(&g)
    );
}

// ---- impact --------------------------------------------------------------

#[test]
fn a_view_breaks_whole_and_a_job_only_stops_its_tables() {
    let g = Lab::new()
        .warehouse("Wh")
        .table("Wh.dbo.t", "id a b")
        .table("Wh.dbo.out", "x y")
        .table("Wh.dbo.log", "m n")
        .sql(
            "Wh",
            &[
                "CREATE VIEW dbo.v AS SELECT a, b FROM dbo.t",
                "CREATE VIEW dbo.only_b AS SELECT b FROM dbo.v",
                "CREATE VIEW dbo.untouched AS SELECT id FROM dbo.t",
                "CREATE VIEW dbo.every AS SELECT * FROM dbo.t",
                "CREATE PROC dbo.load AS INSERT INTO dbo.out (x, y) SELECT a, b FROM dbo.t",
                "CREATE VIEW dbo.after AS SELECT x FROM dbo.out",
                "CREATE VIEW dbo.after_y AS SELECT y FROM dbo.out",
            ],
        )
        .build();
    let i = ask(&g, "dbo.t", "a");
    assert_eq!(
        labels(&i, Effect::Breaks),
        ["Wh.dbo.v", "Wh.dbo.load", "Wh.dbo.only_b"]
    );
    assert_eq!(labels(&i, Effect::Changes), ["Wh.dbo.every"]);
    assert_eq!(labels(&i, Effect::Stale), ["Wh.dbo.after"]);
    let load = &i.hits[1];
    assert_eq!(load.stops_refreshing, ["Wh \u{203a} dbo.out"]);
    assert!(i.listed);
}

#[test]
fn a_question_that_fits_two_tables_is_not_answered() {
    let g = Lab::new()
        .warehouse("W1")
        .warehouse("W2")
        .table("W1.dbo.t", "a")
        .table("W2.dbo.t", "a")
        .build();
    let Err(impact::AskError::ManyTables(_, all)) = target(&g, "dbo.t", "a") else {
        panic!("picked one");
    };
    assert_eq!(all.len(), 2);
    assert!(target(&g, "W2.dbo.t", "a").is_ok());
    assert!(matches!(
        target(&g, "W1.dbo.t", "zz"),
        Err(impact::AskError::NoColumn { .. })
    ));
    assert!(matches!(
        target(&g, "nope", "a"),
        Err(impact::AskError::NoTable(_))
    ));
}

#[test]
fn sources_go_back_to_the_origin() {
    let g = lake()
        .warehouse("Wh")
        .notebook(
            "Nb",
            "Silver",
            &[r#"spark.table("raw").write.saveAsTable("mid")"#],
        )
        .sql(
            "Wh",
            &["CREATE VIEW dbo.v AS SELECT note AS n FROM Silver.dbo.mid"],
        )
        .build();
    let s = sources(&g, &target(&g, "Wh.dbo.v", "n").expect("column"));
    let got: Vec<(String, bool)> = s
        .columns
        .iter()
        .map(|r| (r.label.replace(" \u{203a} ", "."), r.origin))
        .collect();
    // `raw` never lists the column; it is followed by name through the copy.
    assert_eq!(
        got,
        [
            ("Silver.dbo.mid.note".to_string(), false),
            ("Silver.dbo.raw.note".to_string(), true)
        ]
    );
}

#[test]
fn cycles_end() {
    let g = Lab::new()
        .warehouse("Wh")
        .table("Wh.dbo.a", "x")
        .table("Wh.dbo.b", "x")
        .sql(
            "Wh",
            &[
                "CREATE PROC dbo.p AS INSERT INTO dbo.b (x) SELECT x FROM dbo.a",
                "CREATE PROC dbo.q AS INSERT INTO dbo.a (x) SELECT x FROM dbo.b",
            ],
        )
        .build();
    let i = ask(&g, "dbo.a", "x");
    // `p` reads the column, `q` names it in its INSERT list.
    assert_eq!(i.count(Effect::Breaks), 2);
    assert_eq!(i.count(Effect::Stale), 0);
}

// ---- OpenLineage ---------------------------------------------------------

fn run_event(input_ns: &str, input: &str, kind: &str) -> String {
    format!(
        r#"{{"eventType": "{kind}", "eventTime": "2026-12-01T00:00:00Z", "run": {{"runId": "r"}}, "job": {{"namespace": "spark", "name": "nightly.merge"}}, "inputs": [],
 "outputs": [{{"namespace": "fabric-lakehouse://{WS}", "name": "Silver.dbo.out", "facets": {{"columnLineage": {{"_producer": "p", "_schemaURL": "s",
   "fields": {{"y": {{"inputFields": [{{"namespace": "{input_ns}", "name": "{input}", "field": "a", "transformations": [{{"type": "DIRECT", "subtype": "TRANSFORMATION", "description": "upper(a)"}}]}}]}}}},
   "dataset": [{{"namespace": "{input_ns}", "name": "{input}", "field": "b", "transformations": [{{"type": "INDIRECT", "subtype": "FILTER"}}]}}] }} }} }}]}}"#
    )
}

#[test]
fn a_run_event_is_observed_under_either_name_for_a_table() {
    let want = [
        "Silver.dbo.t.a > Silver.dbo.out.y transformation observed",
        "Silver.dbo.t.b > Silver.dbo.out.(rows) filter observed",
    ];
    let new = run_event(
        &format!("fabric-lakehouse://{WS}"),
        "Silver.dbo.t",
        "COMPLETE",
    );
    assert_eq!(links(&lake().event(&new).build()), want);
    let old = run_event(
        &format!("abfss://{WS}@onelake.dfs.fabric.microsoft.com"),
        &format!("/{}/Tables/dbo/t", id("Silver")),
        "COMPLETE",
    );
    assert_eq!(links(&lake().event(&old).build()), want);
    let one_line = |s: &str| s.replace('\n', " ");
    let ndjson = format!("{}\n{}\n", one_line(&new), one_line(&old));
    assert_eq!(links(&lake().event(&ndjson).build()), want);
}

#[test]
fn a_failed_run_an_unknown_host_and_a_broken_file() {
    let failed = run_event(&format!("fabric-lakehouse://{WS}"), "Silver.dbo.t", "FAIL");
    assert_eq!(links(&lake().event(&failed).build()), Vec::<String>::new());
    let other = run_event(
        "fabric-warehouse://abc.datawarehouse.fabric.microsoft.com",
        "Silver.dbo.t",
        "COMPLETE",
    );
    let g = lake().event(&other).build();
    assert!(
        links(&g)[0].starts_with("fabric-warehouse://abc"),
        "{:?}",
        links(&g)
    );
    let g = lake().event("{\"a\": 1}\nnot json").build();
    assert_eq!(unknowns(&g), ["not_parsed: events.json"]);
}

#[test]
fn an_export_reads_back_as_sure_as_it_was() {
    let g = lake()
        .notebook(
            "Nb",
            "Silver",
            &[r#"spark.table("t").select("a").filter("a > 1").write.saveAsTable("out")"#],
        )
        .build();
    let text = export::openlineage_ndjson(&g, "2026-12-24T00:00:00Z");
    for line in text.lines() {
        let e: serde_json::Value = serde_json::from_str(line).expect("json");
        for k in [
            "/eventTime",
            "/producer",
            "/schemaURL",
            "/job/namespace",
            "/job/name",
        ] {
            assert!(
                e.pointer(k)
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty()),
                "{k}"
            );
        }
        assert!(e.get("run").is_none());
    }
    assert_eq!(
        links(&lake().event(&text).build()),
        [
            "Silver.dbo.t.a > Silver.dbo.out.(rows) filter parsed",
            "Silver.dbo.t.a > Silver.dbo.out.a identity parsed",
        ]
    );
}

#[test]
fn a_name_match_is_not_exported_as_lineage() {
    let g = pipeline(&copy_activity(""));
    let e = &export::openlineage(&g, "2026-12-24T00:00:00Z")[0];
    assert!(e.pointer("/outputs/0/facets/columnLineage").is_none());
    assert_eq!(
        e.pointer("/outputs/0/facets/sqlly_evidence/nameMatches")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(4)
    );
}

// ---- exports, limits and coverage ----------------------------------------

#[test]
fn exports_escape_what_they_carry() {
    let g = Lab::new()
        .warehouse("Wh")
        .table("Wh.dbo.t", "a")
        .sql(
            "Wh",
            &["CREATE VIEW dbo.[=v|x] AS SELECT '=1' + a AS [<b>] FROM dbo.t"],
        )
        .build();
    let i = ask(&g, "dbo.t", "a");
    let md = export::impact_markdown(&i);
    assert!(md.contains("\\|x"), "{md}");
    assert!(!md.contains("<b>"));
    assert!(!export::graph_mermaid(&g).contains("<b>"));
    let csv = export::graph_csv(&g);
    assert!(csv.lines().next().is_some_and(|l| l.starts_with("record,")));
    assert!(serde_json::to_string(&export::graph_json(&g)).is_ok());
    assert!(serde_json::to_string(&export::impact_json(&i)).is_ok());
}

#[test]
fn a_limit_marks_the_graph_incomplete() {
    let lab = lake().notebook(
        "Nb",
        "Silver",
        &[r#"spark.table("t").write.saveAsTable("out")"#],
    );
    let g = lab.build_with(Limits {
        edges: 2,
        ..Limits::default()
    });
    assert!(g.truncated);
    assert_eq!(g.edges.len(), 2);
    let g = lab.build_with(Limits {
        item_bytes: 10,
        ..Limits::default()
    });
    assert!(g.truncated);
    assert_eq!(g.not_read.len(), 1);
    assert!(export::impact_markdown(&ask(&g, "Silver.dbo.t", "a")).contains("size limit"));
}

#[test]
fn an_item_whose_code_was_not_read_is_counted() {
    let g = lake().item(ItemType::DataPipeline, "Load").build();
    let c = impact::coverage(&g);
    assert_eq!((c.inspected, c.total), (0, 1));
    assert_eq!(c.not_read[0].0, "Load");
}

#[test]
fn a_git_folder_is_read_by_logical_id_and_by_mapped_id() {
    use super::load::Material;
    struct Folder(std::path::PathBuf);
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = Folder(
        std::env::temp_dir().join(format!("sqlly-column-lineage-git-{}", std::process::id())),
    );
    let write = |path: &str, text: &str| {
        let p = dir.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    };
    let platform = |t: &str, n: &str, id: &str| {
        format!(
            r#"{{"metadata": {{"type": "{t}", "displayName": "{n}"}}, "config": {{"version": "2.0", "logicalId": "{id}"}}}}"#
        )
    };
    write(
        "Gold.Lakehouse/.platform",
        &platform("Lakehouse", "Gold", "aaaaaaaa-0000-4000-8000-000000000001"),
    );
    write(
        "Wh.Warehouse/.platform",
        &platform("Warehouse", "Wh", "aaaaaaaa-0000-4000-8000-000000000002"),
    );
    write(
        "Wh.Warehouse/dbo/Views/v.sql",
        "CREATE VIEW [dbo].[v] AS\r\nSELECT Region FROM [Gold].[dbo].[orders];\r\nGO\r\n",
    );
    write(
        "Sales.SemanticModel/.platform",
        &platform(
            "SemanticModel",
            "Sales",
            "aaaaaaaa-0000-4000-8000-000000000003",
        ),
    );
    write(
        "Sales.SemanticModel/definition/tables/Orders.tmdl",
        "table Orders\n\tcolumn Region\n\t\tsourceColumn: Region\n\n\tpartition Orders = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: orders\n\t\t\tschemaName: dbo\n\t\t\texpressionSource: Db\n",
    );
    write(
        "Sales.SemanticModel/definition/expressions.tmdl",
        "expression Db = Sql.Database(\"h.fabric.microsoft.com\", \"bbbbbbbb-0000-4000-8000-000000000009\")\n",
    );
    write(
        "Rep.Report/.platform",
        &platform("Report", "Rep", "aaaaaaaa-0000-4000-8000-000000000004"),
    );
    write(
        "Rep.Report/definition.pbir",
        r#"{"datasetReference": {"byPath": {"path": "../Sales.SemanticModel"}}}"#,
    );
    write(
        "Rep.Report/definition/pages/p/visuals/v/visual.json",
        r#"{"name": "v", "visual": {"visualType": "card", "q": {"Column": {"Expression": {"SourceRef": {"Entity": "Orders"}}, "Property": "Region"}}}}"#,
    );

    let items = crate::git_diff::read_local_git_folder(&dir.0).expect("items");
    let mut m = Material::from_git(items, "repo");
    let run = |m: &Material| {
        m.build(Limits::default(), &|| false, &mut |_, _| {})
            .expect("graph")
    };
    let g = run(&m);
    assert_eq!(
        labels(&ask(&g, "Gold.dbo.orders", "Region"), Effect::Breaks),
        ["Wh.dbo.v"]
    );
    // The model names its source by an ID a Git folder does not hold. It is
    // not followed, and the answer says it may be this table.
    let i = ask(&g, "Gold.dbo.orders", "Region");
    assert_eq!(i.open.len(), 1, "{:?}", i.open);
    assert_eq!(i.open[0].reason, UnknownReason::OutsideSource);
    assert!(i.open[0].subject.contains("bbbbbbbb"), "{:?}", i.open);
    assert!(i.open[0].label.starts_with("Sales"), "{:?}", i.open);

    assert!(m.map_id("x", "Nope").is_err());
    m.map_id("bbbbbbbb-0000-4000-8000-000000000009", "Gold")
        .expect("mapped");
    let g = run(&m);
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(
        labels(&ask(&g, "Gold.dbo.orders", "Region"), Effect::Breaks),
        ["Wh.dbo.v", "Sales.Orders", "Rep.p.card v"]
    );
}

#[test]
fn a_live_workspace_keeps_what_could_not_be_read() {
    use super::load::Material;
    use crate::rest::FabricClient;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};
    let text = "# Fabric notebook source\n\n# CELL ********************\n\nspark.table(\"Silver.t\").select(\"a\").write.saveAsTable(\"Silver.out\")\n";
    let body = serde_json::json!({"definition": {"parts": [{"path": "notebook-content.py", "payload": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, text), "payloadType": "InlineBase64"}]}}).to_string();
    let transport = FakeTransport::always(reply(200, &body));
    let client = FabricClient::new(&transport, &NoSleep, "tok");
    let lab = Lab::new()
        .warehouse("Wh")
        .item(ItemType::Notebook, "A")
        .item(ItemType::Notebook, "B")
        .item(ItemType::KqlQueryset, "Kql");
    let inventory = crate::model::Inventory {
        workspaces: Vec::new(),
        items: lab.items,
        failed_workspaces: vec![crate::model::FailedWorkspace {
            id: "w2".into(),
            name: "Finance".into(),
            reason: "HTTP 403".into(),
            kind: crate::model::ListingFailure::NoAccess,
            code: None,
            request_id: None,
        }],
        complete: false,
        source: crate::model::FactSource::FabricRest,
        observed_at: chrono::Utc::now(),
    };
    let mut seen = Vec::new();
    let mut m = run(Material::from_service(&client, &inventory, 1, |d, t| {
        seen.push((d, t))
    }));
    assert_eq!(seen, [(1, 1)]);
    let graph = |m: &Material| {
        m.build(Limits::default(), &|| false, &mut |_, _| {})
            .expect("graph")
    };
    let c = impact::coverage(&graph(&m));
    assert_eq!((c.inspected, c.total), (1, 4));
    let names: Vec<&str> = c.not_read.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["B", "Finance", "Kql", "Wh"]);
    assert!(c.not_read.iter().all(|(_, reason)| !reason.is_empty()));
    // The warehouse's SQL can be handed over as a script.
    m.add_sql(
        "Wh",
        "CREATE VIEW dbo.v AS SELECT 1 AS x\nGO\nCREATE VIEW dbo.w AS SELECT x FROM dbo.v".into(),
    )
    .expect("warehouse");
    let g = graph(&m);
    assert_eq!(into(&g, "Wh.dbo.w"), ["Wh.dbo.v.x > x identity"]);
    assert_eq!(impact::coverage(&g).inspected, 2);
}

#[test]
fn relationships_and_row_level_security_break_with_their_column() {
    let g = model(TABLE, &[]);
    let i = ask(&g, "Silver.dbo.t", "a");
    assert!(
        i.hits
            .iter()
            .any(|h| h.kind == super::graph::ProcessKind::SecurityRule),
        "{:?}",
        labels(&i, Effect::Breaks)
    );
    let relationships = "relationship r1\n\tfromColumn: Customer.Name\n\ttoColumn: Other.Name\n";
    let other = "table Other\n\tcolumn Name\n\t\tsourceColumn: c\n\n\tpartition Other = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: u\n\t\t\tschemaName: dbo\n\t\t\texpressionSource: DatabaseQuery\n";
    let expressions = format!(
        "expression DatabaseQuery = Sql.Database(\"h.fabric.microsoft.com\", \"{}\")\n",
        id("Silver")
    );
    let g = lake()
        .item(ItemType::SemanticModel, "Sales")
        .def(
            "Sales",
            &[
                ("definition/tables/Customer.tmdl", TABLE),
                ("definition/tables/Other.tmdl", other),
                ("definition/expressions.tmdl", &expressions),
                ("definition/relationships.tmdl", relationships),
            ],
        )
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    for (table, column) in [("Silver.dbo.t", "a"), ("Silver.dbo.u", "c")] {
        let i = ask(&g, table, column);
        assert!(
            i.hits
                .iter()
                .any(|h| h.kind == super::graph::ProcessKind::Relationship),
            "{table}: {:?}",
            labels(&i, Effect::Breaks)
        );
    }
}

#[test]
fn catalog_rows_become_a_stores_sql() {
    use super::load::{CATALOG_ROWS, Material, store_sql};
    let row =
        |a: &str, b: &str, c: Option<&str>| [Some(a.into()), Some(b.into()), c.map(str::to_string)];
    let ep = super::testkit::key("SilverEp");
    let sql = store_sql(
        &ep,
        vec![
            row("dbo", "hidden", None),
            row("dbo", "v", Some("CREATE VIEW dbo.v AS SELECT x FROM dbo.t")),
        ],
        vec![
            row("dbo", "t", Some("x")),
            row("dbo", "t", Some("y")),
            row("dbo", "u", Some("z")),
        ],
        Some(Vec::new()),
    )
    .expect("complete");
    assert_eq!(sql.tables.len(), 2);
    assert_eq!(sql.tables[0].columns, ["x", "y"]);
    let mut lab = Lab::new()
        .lakehouse("Silver")
        .item(ItemType::SqlEndpoint, "SilverEp");
    lab.items[1].display_name = "Silver".into();
    let mut m = Material {
        items: lab.items,
        modules: sql.modules,
        tables: sql.tables,
        ..Material::default()
    };
    let run = |m: &Material| {
        m.build(Limits::default(), &|| false, &mut |_, _| {})
            .expect("graph")
    };
    let g = run(&m);
    assert_eq!(into(&g, "Silver.dbo.v"), ["Silver.dbo.t.x > x identity"]);
    assert_eq!(unknowns(&g), ["not_readable: dbo.hidden"]);
    // A store with no SQL at all still counts as read.
    m.modules.clear();
    assert_eq!(impact::coverage(&run(&m)).not_read.len(), 1);
    m.sql_read.push(super::testkit::key("Silver"));
    assert_eq!(impact::coverage(&run(&m)).not_read.len(), 0);

    // A cut result never passes for a complete one.
    let many = |n: usize| vec![row("dbo", "t", Some("x")); n];
    assert!(store_sql(&ep, many(CATALOG_ROWS), Vec::new(), None).is_none());
    let cut = store_sql(&ep, Vec::new(), many(CATALOG_ROWS), None).expect("modules complete");
    assert!(cut.tables.is_empty());
}
