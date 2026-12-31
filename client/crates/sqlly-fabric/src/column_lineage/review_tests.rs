//! Cases an independent review of the readers turned up: wrong links, lost
//! unknowns and inputs that hung or crashed.

use super::export;
use super::graph::{Evidence, Limits};
use super::impact::{Effect, impact, sources, target};
use super::testkit::{Lab, WS, ask, id, into, key, labels, links, unknowns};
use crate::definition::{PartProblem, RejectedPart};
use crate::model::ItemType;

fn wh(files: &[&str]) -> Lab {
    Lab::new()
        .warehouse("Wh")
        .table("Wh.dbo.t", "id a b amt")
        .table("Wh.dbo.u", "id c d")
        .sql("Wh", files)
}

fn lake() -> Lab {
    Lab::new()
        .lakehouse("Silver")
        .table("Silver.dbo.t", "id a b amt")
        .table("Silver.dbo.u", "id c d")
}

fn py(cell: &str) -> (Vec<String>, Vec<String>) {
    let g = lake().notebook("Nb", "Silver", &[cell]).build();
    (into(&g, "Silver.dbo.out"), unknowns(&g))
}

// ---- impact --------------------------------------------------------------

#[test]
fn naming_a_column_through_a_star_breaks() {
    let g = wh(&[
        "CREATE VIEW dbo.derived AS SELECT x.a FROM (SELECT * FROM dbo.t) x",
        "CREATE PROCEDURE dbo.load AS SELECT * INTO #t FROM dbo.t; INSERT INTO dbo.u (c) SELECT a FROM #t;",
        "CREATE PROCEDURE dbo.copy AS SELECT * INTO #t FROM dbo.t; SELECT * FROM #t;",
    ])
    .build();
    let i = ask(&g, "t", "a");
    assert_eq!(
        labels(&i, Effect::Breaks),
        ["Wh.dbo.derived", "Wh.dbo.load"]
    );
    assert_eq!(labels(&i, Effect::Changes), ["Wh.dbo.copy"]);
}

#[test]
fn a_frame_that_only_passes_a_column_on_loses_it() {
    let g = lake()
        .notebook(
            "Pass",
            "Silver",
            &[r#"spark.table("t").write.saveAsTable("g")"#],
        )
        .notebook(
            "Names",
            "Silver",
            &[r#"spark.table("t").select("a").write.saveAsTable("h")"#],
        )
        .build();
    let i = ask(&g, "t", "a");
    assert_eq!(labels(&i, Effect::Breaks), ["Names.cell 1"]);
    assert_eq!(labels(&i, Effect::Changes), ["Pass.cell 1"]);
}

#[test]
fn columns_that_feed_each_other_do_not_loop() {
    let g = wh(&[
        "CREATE VIEW dbo.v AS SELECT * FROM dbo.w",
        "CREATE VIEW dbo.w AS SELECT v.a, t.b FROM dbo.v v JOIN dbo.t t ON t.a = v.a",
        "CREATE PROCEDURE dbo.p1 AS INSERT INTO dbo.u (c, d) SELECT a, b FROM dbo.t;",
        "CREATE PROCEDURE dbo.p2 AS UPDATE dbo.t SET a = u.c, b = u.d FROM dbo.t JOIN dbo.u u ON u.id = t.id;",
        "CREATE PROCEDURE dbo.p3 AS INSERT INTO dbo.u (d) SELECT c FROM dbo.u;",
    ])
    .build();
    for (table, column) in [("t", "a"), ("t", "b"), ("u", "c"), ("u", "d")] {
        let i = ask(&g, table, column);
        assert!(!i.hits.is_empty());
        let s = sources(&g, &target(&g, table, column).unwrap());
        assert!(!s.columns.is_empty());
    }
}

#[test]
fn unread_code_that_names_only_the_table_is_listed() {
    let g = wh(&[
        "CREATE PROCEDURE dbo.dyn AS EXEC('SELECT * FROM dbo.t');",
        "CREATE PROCEDURE dbo.other AS EXEC('SELECT * FROM dbo.nowhere');",
    ])
    .build();
    let i = ask(&g, "t", "a");
    assert_eq!(i.open.len(), 1);
    assert!(i.open[0].label.ends_with("dbo.dyn"));
    let s = sources(&g, &target(&g, "t", "a").unwrap());
    assert_eq!(s.open.len(), 1);
}

#[test]
fn a_name_late_in_a_long_statement_is_still_seen() {
    let filler: Vec<String> = (0..600).map(|n| format!("'{n}'")).collect();
    let sql = format!(
        "CREATE PROCEDURE dbo.long AS FROBNICATE {} , dbo.t.amt;",
        filler.join(", ")
    );
    let g = wh(&[&sql]).build();
    assert_eq!(ask(&g, "t", "amt").open.len(), 1);
}

// ---- T-SQL ---------------------------------------------------------------

#[test]
fn emptied_temp_tables_hold_nothing() {
    for clear in ["TRUNCATE TABLE #x;", "DELETE FROM #x;"] {
        let g = wh(&[&format!(
            "CREATE PROCEDURE dbo.p AS SELECT a AS v INTO #x FROM dbo.t; {clear} INSERT INTO #x (v) SELECT c FROM dbo.u; INSERT INTO dbo.out (v) SELECT v FROM #x;"
        )])
        .build();
        assert_eq!(
            into(&g, "Wh.dbo.out"),
            ["Wh.dbo.u.c > v identity"],
            "{clear}"
        );
    }
}

#[test]
fn order_by_takes_the_select_list_name() {
    let g = wh(&["CREATE VIEW dbo.v AS SELECT TOP 5 b AS a FROM dbo.t ORDER BY a"]).build();
    assert_eq!(
        into(&g, "Wh.dbo.v"),
        ["Wh.dbo.t.b > (rows) sort", "Wh.dbo.t.b > a identity"]
    );
}

#[test]
fn merge_star_writes_only_columns_the_target_has() {
    let g = lake()
        .table("Silver.dbo.out", "id c")
        .notebook(
            "Nb",
            "Silver",
            &["%%sql\nMERGE INTO out USING u ON out.id = u.id WHEN MATCHED THEN UPDATE SET * WHEN NOT MATCHED THEN INSERT *"],
        )
        .build();
    let found = into(&g, "Silver.dbo.out");
    assert!(found.contains(&"Silver.dbo.u.c > c identity".to_string()));
    assert!(!found.iter().any(|l| l.contains("> d ")), "{found:?}");
}

#[test]
fn compound_assignment_reads_what_it_adds_to() {
    let g = wh(&["CREATE PROCEDURE dbo.p AS UPDATE dbo.t\nSET amt += b\nWHERE a = 1;"]).build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    assert_eq!(
        into(&g, "Wh.dbo.t"),
        ["Wh.dbo.t.a > amt filter", "Wh.dbo.t.b > amt transformation"]
    );
    let g = wh(&["CREATE PROCEDURE dbo.p AS DECLARE @x int = (SELECT MAX(a) FROM dbo.t); SET @x += 1; INSERT INTO dbo.out (v) VALUES (@x);"]).build();
    assert_eq!(into(&g, "Wh.dbo.out"), ["Wh.dbo.t.a > v aggregation"]);
}

#[test]
fn procedures_and_functions_of_the_users_are_followed() {
    let g = wh(&[
        "CREATE PROCEDURE dbo.sp_load AS INSERT INTO dbo.u (c) SELECT a FROM dbo.t;",
        "CREATE PROCEDURE dbo.run AS EXEC dbo.sp_load; EXEC sp_executesql N'SELECT 1'; EXEC sp_who2;",
        "CREATE FUNCTION dbo.total (@id int) RETURNS int AS BEGIN DECLARE @r int; SELECT @r = SUM(amt) FROM dbo.t WHERE id = @id; RETURN @r; END",
        "CREATE VIEW dbo.v AS SELECT dbo.total(id) AS total FROM dbo.u",
        "CREATE FUNCTION dbo.filled () RETURNS @o TABLE (k int, v int) AS BEGIN INSERT INTO @o (k, v) SELECT id, b FROM dbo.t; RETURN; END",
        "CREATE VIEW dbo.w AS SELECT v FROM dbo.filled()",
    ])
    .build();
    assert_eq!(
        labels(&ask(&g, "t", "a"), Effect::Breaks),
        ["Wh.dbo.run", "Wh.dbo.sp_load"]
    );
    let amt = ask(&g, "t", "amt");
    assert!(labels(&amt, Effect::Breaks).contains(&"Wh.dbo.total".to_string()));
    assert!(labels(&amt, Effect::Breaks).contains(&"Wh.dbo.v".to_string()));
    assert_eq!(
        into(&g, "Wh.dbo.filled"),
        ["Wh.dbo.t.b > v identity", "Wh.dbo.t.id > k identity"]
    );
    assert_eq!(into(&g, "Wh.dbo.w"), ["Wh.dbo.filled.v > v identity"]);
}

#[test]
fn a_trigger_reads_the_table_it_is_on() {
    let g = wh(&["CREATE TRIGGER dbo.audit ON dbo.t AFTER INSERT AS BEGIN INSERT INTO dbo.u (c) SELECT i.a FROM inserted i; END"]).build();
    assert_eq!(into(&g, "Wh.dbo.u"), ["Wh.dbo.t.a > c identity"]);
}

#[test]
fn output_that_goes_elsewhere_is_an_unknown() {
    let g = wh(&[
        "CREATE PROCEDURE dbo.p AS DELETE FROM dbo.t OUTPUT deleted.a INTO dbo.u (c) WHERE b = 1;",
        "CREATE PROCEDURE dbo.q AS DECLARE @n int; EXEC dbo.missing @n OUTPUT; INSERT INTO dbo.out (v) VALUES (@n);",
    ])
    .build();
    assert_eq!(into(&g, "Wh.dbo.u"), ["Wh.dbo.t.a > c identity"]);
    assert!(
        g.unknowns
            .iter()
            .any(|u| u.target.is_some() && u.subject.contains("@n OUTPUT"))
    );
}

#[test]
fn a_stray_end_does_not_end_the_procedure() {
    let g = wh(&["CREATE PROCEDURE dbo.p AS IF %% BEGIN SELECT 1; END INSERT INTO dbo.u (c) SELECT a FROM dbo.t;"]).build();
    assert_eq!(into(&g, "Wh.dbo.u"), ["Wh.dbo.t.a > c identity"]);
}

#[test]
fn deep_nesting_is_reported_not_dropped() {
    let sql = format!(
        "CREATE PROCEDURE dbo.p AS {} INSERT INTO dbo.u (c) SELECT a FROM dbo.t; {}",
        "BEGIN ".repeat(300),
        "END ".repeat(300)
    );
    let g = wh(&[&sql]).build();
    assert_eq!(ask(&g, "t", "a").open.len(), 1);
}

// ---- Spark SQL -----------------------------------------------------------

#[test]
fn using_keeps_the_order_it_was_written_in() {
    let g = Lab::new()
        .lakehouse("Silver")
        .table("Silver.dbo.l", "x k2 k1")
        .table("Silver.dbo.r", "k1 k2 y")
        .notebook(
            "Nb",
            "Silver",
            &["%%sql\nINSERT INTO out (p, q, r, s) SELECT * FROM l JOIN r USING (k2, k1)"],
        )
        .build();
    let found = into(&g, "Silver.dbo.out");
    for want in [
        "Silver.dbo.l.k2 > p identity",
        "Silver.dbo.l.k1 > q identity",
        "Silver.dbo.l.x > r identity",
        "Silver.dbo.r.y > s identity",
    ] {
        assert!(found.contains(&want.to_string()), "{want} in {found:?}");
    }
}

#[test]
fn an_unreadable_temp_view_replaces_the_old_one() {
    let g = lake()
        .notebook(
            "Nb",
            "Silver",
            &["%%sql\nCREATE OR REPLACE TEMP VIEW v AS SELECT a AS x FROM t;\nCREATE OR REPLACE TEMP VIEW v AS SELECT %% nonsense FROM u;\nINSERT INTO out (x) SELECT x FROM v"],
        )
        .build();
    assert_eq!(into(&g, "Silver.dbo.out"), Vec::<String>::new());
    assert!(!g.unknowns.is_empty());
}

// ---- PySpark -------------------------------------------------------------

#[test]
fn paths_with_letters_that_change_length_do_not_crash() {
    let (_, open) = py(
        "df = spark.read.load(\"İİİ/Tables/t\")\ndf.write.save(\"abfss://İ@onelake.dfs.fabric.microsoft.com/İ.Lakehouse/Files/İ/x\")\ndf.write.save(\"İİİİFILES/ü\")",
    );
    let _ = open;
}

#[test]
fn lists_changed_in_place_keep_their_changes() {
    let (found, _) = py(r#"cols = ["a"]
cols.append("b")
cols.extend(["amt"])
spark.table("t").select(cols).write.saveAsTable("out")"#);
    assert_eq!(found.len(), 3, "{found:?}");
    let (found, open) = py(r#"cols = ["a", "b"]
cols.remove("a")
spark.table("t").select(cols).write.saveAsTable("out")"#);
    assert_eq!(found, Vec::<String>::new());
    assert!(!open.is_empty());
    let (found, open) = py(r#"def widen(l):
    l.append("b")
cols = ["a"]
widen(cols)
spark.table("t").select(cols).write.saveAsTable("out")"#);
    assert_eq!(found, Vec::<String>::new());
    assert!(!open.is_empty());
}

#[test]
fn a_union_that_allows_missing_columns_is_ambiguous() {
    let lab = || Lab::new().lakehouse("Silver");
    let cell = |extra: &str| {
        format!(
            r#"spark.table("x").unionByName(spark.table("y"){extra}).select("a").write.saveAsTable("out")"#
        )
    };
    let strict = lab().notebook("Nb", "Silver", &[&cell("")]).build();
    assert_eq!(into(&strict, "Silver.dbo.out").len(), 2);
    let loose = lab()
        .notebook("Nb", "Silver", &[&cell(", allowMissingColumns=True")])
        .build();
    assert_eq!(into(&loose, "Silver.dbo.out"), Vec::<String>::new());
    assert_eq!(unknowns(&loose), ["ambiguous: a"]);
}

#[test]
fn code_after_an_early_return_is_read() {
    let (found, _) = py(r#"def load(name):
    if name is None:
        return None
    df = spark.table(name)
    df.select("a").write.saveAsTable("out")
load("t")"#);
    assert_eq!(found, ["Silver.dbo.t.a > a identity"]);
}

#[test]
fn dropping_one_sides_key_keeps_the_other() {
    let (found, open) = py(r#"a = spark.table("t")
b = spark.table("u")
a.join(b, a.id == b.id).drop(b.id).select("id", "c").write.saveAsTable("out")"#);
    assert_eq!(open, Vec::<String>::new());
    assert!(
        found.contains(&"Silver.dbo.t.id > id identity".to_string()),
        "{found:?}"
    );
    assert!(!found.contains(&"Silver.dbo.u.id > id identity".to_string()));
}

#[test]
fn conditions_name_columns_too() {
    let g = lake()
        .notebook(
            "Nb",
            "Silver",
            &["from pyspark.sql.functions import col\nif spark.table(\"t\").filter(col(\"b\") > 1).count() > 0:\n    pass\nassert spark.table(\"u\").where(\"d = 1\").isEmpty()"],
        )
        .build();
    assert_eq!(labels(&ask(&g, "t", "b"), Effect::Breaks).len(), 1);
    assert_eq!(labels(&ask(&g, "u", "d"), Effect::Breaks).len(), 1);
}

#[test]
fn code_that_is_handed_over_or_never_called_is_listed() {
    let g = lake()
        .notebook(
            "Built",
            "Silver",
            &["q = \"SELECT amt FROM t WHERE \" + cond\nspark.sql(q)"],
        )
        .notebook(
            "Handed",
            "Silver",
            &["def one(n):\n    spark.table(\"t\").select(\"amt\").write.saveAsTable(n)\npool.map(one, names)"],
        )
        .notebook(
            "Library",
            "Silver",
            &["def shared():\n    return spark.table(\"t\").select(\"amt\")"],
        )
        .build();
    let open = ask(&g, "t", "amt").open;
    for name in ["Built", "Handed", "Library"] {
        assert!(
            open.iter().any(|o| o.label.contains(name)),
            "{name}: {open:?}"
        );
    }
}

#[test]
fn a_limit_in_one_notebook_does_not_stop_the_next() {
    let limits = Limits {
        work: 400,
        ..Limits::default()
    };
    let big = "x = spark.table(\"t\")\n".repeat(400);
    let g = lake()
        .notebook("Big", "Silver", &[&big])
        .notebook(
            "Small",
            "Silver",
            &[r#"spark.table("t").select("a").write.saveAsTable("out")"#],
        )
        .build_with(limits);
    assert!(g.truncated);
    assert!(unknowns(&g).iter().any(|u| u.starts_with("limit")));
    assert_eq!(into(&g, "Silver.dbo.out"), ["Silver.dbo.t.a > a identity"]);
}

// ---- pipelines, models, reports ------------------------------------------

#[test]
fn pipeline_mappings_by_position_and_odd_activities() {
    let copy = format!(
        r#"{{"properties":{{"activities":[
          {{"name":"c","type":"Copy","typeProperties":{{
            "source":{{"type":"DataWarehouseSource","datasetSettings":{{"schema":[],"typeProperties":{{"schema":"dbo","table":"t"}},"linkedService":{{"properties":{{"typeProperties":{{"artifactId":"{0}"}}}}}}}}}},
            "sink":{{"type":"DataWarehouseSink","datasetSettings":{{"schema":[],"typeProperties":{{"schema":"dbo","table":"u"}},"linkedService":{{"properties":{{"typeProperties":{{"artifactId":"{0}"}}}}}}}}}},
            "translator":{{"type":"TabularTranslator","mappings":[
              {{"source":{{"ordinal":2}},"sink":{{"name":"c"}}}},
              {{"source":{{"name":"b"}},"sink":{{"ordinal":3}}}},
              {{"source":{{"path":"$['x']"}},"sink":{{"name":"id"}}}}
            ]}}}}}},
          {{"name":"custom","type":"DatabricksNotebook","typeProperties":{{"notebookPath":"/reads/t"}}}}
        ]}}}}"#,
        id("Wh")
    );
    let g = wh(&[])
        .item(ItemType::DataPipeline, "Pipe")
        .def("Pipe", &[("pipeline-content.json", &copy)])
        .build();
    assert_eq!(
        into(&g, "Wh.dbo.u"),
        ["Wh.dbo.t.a > c identity", "Wh.dbo.t.b > d identity"]
    );
    let open = unknowns(&g);
    assert!(
        open.iter().any(|u| u.contains("DatabricksNotebook")),
        "{open:?}"
    );
    assert_eq!(open.len(), 2, "{open:?}");
}

#[test]
fn unreadable_parts_are_not_counted_as_read() {
    let mut lab = lake()
        .item(ItemType::SemanticModel, "Model")
        .def("Model", &[("model.bim", "{ not json, Silver t amt")])
        .item(ItemType::Notebook, "Broken")
        .def("Broken", &[("artifact.content.ipynb", "{ t amt")])
        .notebook("Partly", "Silver", &["pass"]);
    lab.defs[2].1.rejected.push(RejectedPart {
        raw_path: "extra.py".into(),
        problem: PartProblem::BadBase64,
    });
    let g = lab.build();
    let i = ask(&g, "t", "amt");
    assert_eq!(i.open.len(), 2, "{:?}", i.open);
    assert!(!g.inspected.contains(&key("Partly")));
    assert!(
        i.coverage
            .not_read
            .iter()
            .any(|(_, why)| why.contains("extra.py"))
    );
}

#[test]
fn a_measure_fails_with_its_format_string() {
    let bim = r#"{"model":{"tables":[{"name":"Sales","columns":[{"name":"Amount"},{"name":"Currency"},{"name":"Goal"}],
      "measures":[{"name":"Total","expression":"SUM(Sales[Amount])","formatStringDefinition":{"expression":"SELECTEDVALUE(Sales[Currency])"},"kpi":{"targetExpression":"SUM(Sales[Goal])"}}]}]}}"#;
    let tmdl = "table Sales\n\tmeasure Total = SUM(Sales[Amount])\n\t\tformatStringDefinition = SELECTEDVALUE(Sales[Currency])\n\t\tkpi\n\t\t\ttargetExpression = SUM(Sales[Goal])\n\tcolumn Amount\n\t\tsourceColumn: Amount\n\tcolumn Currency\n\t\tsourceColumn: Currency\n\tcolumn Goal\n\t\tsourceColumn: Goal\n";
    for (path, text) in [("model.bim", bim), ("definition/tables/Sales.tmdl", tmdl)] {
        let g = Lab::new()
            .item(ItemType::SemanticModel, "Model")
            .def("Model", &[(path, text)])
            .build();
        for column in ["Amount", "Currency", "Goal"] {
            let i = ask(&g, "Sales", column);
            assert_eq!(labels(&i, Effect::Breaks).len(), 1, "{path} {column}");
        }
    }
}

#[test]
fn power_query_steps_that_name_columns_use_them() {
    let m = format!(
        "section Section1;\nshared Q = let\n  Source = Lakehouse.Contents(null),\n  W = Source{{[workspaceId = \"{WS}\"]}}[Data],\n  L = W{{[lakehouseId = \"{}\"]}}[Data],\n  T = L{{[Id = \"t\", ItemKind = \"Table\"]}}[Data],\n  F = Table.FillDown(T, {{\"b\"}}),\n  R = Table.ReplaceValue(F, null, each [id], Replacer.ReplaceValue, {{\"a\"}})\nin R;\n",
        id("Silver")
    );
    let g = lake()
        .item(ItemType::Dataflow, "Flow")
        .def("Flow", &[("mashup.pq", &m)])
        .build();
    assert_eq!(unknowns(&g), Vec::<String>::new());
    let i = ask(&g, "t", "b");
    assert_eq!(labels(&i, Effect::Breaks).len(), 1);
    let i = ask(&g, "t", "id");
    assert!(
        i.columns.iter().any(|c| c.label.ends_with("a")),
        "{:?}",
        i.columns
    );
}

// ---- OpenLineage ---------------------------------------------------------

#[test]
fn our_own_export_comes_back_no_surer_than_it_went_out() {
    let lab = || {
        lake().notebook(
            "Nb",
            "Silver",
            &[
                r#"spark.table("t").select("a").write.saveAsTable("out")"#,
                r#"spark.table("raw").write.saveAsTable("cooked")"#,
            ],
        )
    };
    let g = lab().build();
    let lines: Vec<String> = export::openlineage(&g, "2026-01-01T00:00:00Z")
        .iter()
        .map(ToString::to_string)
        .collect();
    let mut back = lake();
    back.events.push(("own.ndjson".into(), lines.join("\n")));
    let back = back.build();
    assert_eq!(links(&back), links(&g));
    assert!(back.edges.iter().all(|e| e.evidence == Evidence::Parsed));
}

#[test]
fn nothing_a_failed_run_said_is_kept() {
    let event = |kind: &str, run: &str, out: &str| {
        format!(
            r#"{{"eventType":"{kind}","run":{{"runId":"{run}"}},"job":{{"namespace":"n","name":"{out}"}},"outputs":[{{"namespace":"x","name":"{out}","facets":{{"columnLineage":{{"fields":{{"c":{{"inputFields":[{{"namespace":"x","name":"src","field":"c"}}]}}}}}}}}}}]}}"#
        )
    };
    let text = [
        event("START", "r1", "bad"),
        event("RUNNING", "r1", "bad"),
        event("FAIL", "r1", "bad"),
        event("START", "r2", "good"),
        event("COMPLETE", "r2", "good"),
    ]
    .join("\n");
    let g = lake().event(&text).build();
    assert_eq!(links(&g).len(), 1);
    assert!(links(&g)[0].contains("good"));
}

// ---- exports -------------------------------------------------------------

#[test]
fn csv_says_which_column_and_what_was_not_read() {
    let g = lake()
        .item(ItemType::Notebook, "Unread")
        .notebook(
            "Nb",
            "Silver",
            &[r#"spark.table("t").select("a").write.saveAsTable("out")"#],
        )
        .build();
    let i = impact(&g, &target(&g, "t", "a").unwrap());
    let csv = export::impact_csv(&i);
    assert!(csv.starts_with("table,column,status,"));
    assert!(csv.lines().skip(1).all(|l| l.contains("dbo.t,a,")), "{csv}");
    let s = sources(&g, &target(&g, "out", "a").unwrap());
    assert!(export::sources_csv(&s).contains("not_read"));
}

#[test]
fn a_file_without_events_is_told_apart_from_one_with_a_broken_line() {
    use super::openlineage::count_events;
    let good = r#"{"job":{"namespace":"n","name":"j"},"outputs":[]}"#;
    assert_eq!(count_events("not json {"), (0, Some(1)));
    assert_eq!(count_events("{\"a\": 1}"), (0, None));
    assert_eq!(count_events(good), (1, None));
    assert_eq!(count_events(&format!("[{good},{good}]")), (2, None));
    assert_eq!(
        count_events(&format!("{good}\r\n\r\noops\r\n{good}")),
        (2, Some(3))
    );
}

#[test]
fn a_report_visual_points_at_its_own_line() {
    use super::graph::{Limits, ProcessKind};
    use super::impact::{impact, target};
    use super::sample::{COLUMN, TABLE, sample_material};
    let g = sample_material(chrono::Utc::now())
        .build(Limits::default(), &|| false, &mut |_, _| {})
        .expect("graph");
    let answer = impact(&g, &target(&g, TABLE, COLUMN).expect("column"));
    let visual = answer
        .hits
        .iter()
        .find(|h| h.kind == ProcessKind::Visual)
        .expect("visual");
    assert_eq!((visual.path.as_str(), visual.line), ("report.json", 4));
}
