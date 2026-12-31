//! What a name means can change while code runs, and a table can have more
//! than one name. Each case here once gave nothing for the right table, or a
//! certain answer for the wrong one.

use super::graph::{ColumnGraph, glob};
use super::impact::{Effect, Impact};
use super::sql::may_move;
use super::testkit::{Lab, ask, id, labels};
use crate::model::ItemType;

const USE_IT: &str = "spark.table(\"orders\").select(\"Region\").show()";

/// Two lakehouses with the same tables.
fn lakes() -> Lab {
    Lab::new()
        .lakehouse("LH")
        .lakehouse("L2")
        .table("LH.dbo.orders", "id Region")
        .table("L2.dbo.orders", "id Region")
        .table("L2.dbo.cust", "id Region")
}

fn cells(cells: &[&str]) -> ColumnGraph {
    lakes().notebook("Nb", "LH", cells).build()
}

fn breaks(g: &ColumnGraph, table: &str) -> usize {
    ask(g, table, "Region").count(Effect::Breaks)
}

fn rows(i: &Impact) -> Vec<String> {
    i.elsewhere
        .iter()
        .filter(|o| o.reason.id() == "unread_table")
        .map(|o| o.subject.replace(" \u{203a} ", "."))
        .collect()
}

/// The use is in `L2` and nowhere else.
fn is_in_l2(name: &str, g: &ColumnGraph) {
    assert_eq!(breaks(g, "L2.dbo.orders"), 1, "{name}: L2");
    let other = ask(g, "LH.dbo.orders", "Region");
    assert_eq!(
        labels(&other, Effect::Breaks),
        Vec::<String>::new(),
        "{name}: LH"
    );
}

/// Nobody can say which of the two it is: both say so, neither is certain.
fn is_open(name: &str, g: &ColumnGraph) {
    for table in ["LH.dbo.orders", "L2.dbo.orders"] {
        let i = ask(g, table, "Region");
        assert_eq!(i.count(Effect::Breaks), 0, "{name}: {table}");
        assert!(!i.open.is_empty(), "{name}: {table} is silent");
    }
}

#[test]
fn every_way_to_change_the_current_database_counts() {
    for first in [
        "spark.catalog.setCurrentDatabase(\"L2\")",
        "spark.catalog.setCurrentDatabase(\"L2.dbo\")",
        "spark.catalog.setCurrentDatabase(dbName=\"L2\")",
        "db = \"L2\"\nspark.catalog.setCurrentDatabase(db)",
        "c = spark.catalog\nc.setCurrentDatabase(\"L2\")",
        "spark.catalog.setCurrentCatalog(\"L2\")",
        "spark.sql(\"USE L2\")",
        "spark.sql(\"USE L2.dbo\")",
        "spark.sql(\"USE DATABASE L2\")",
        "spark.sql(\"USE SCHEMA L2.dbo\")",
        "spark.sql(\"USE CATALOG L2\")",
        "spark.sql(\"USE spark_catalog.L2\")",
        "spark.sql(\"SET CATALOG L2\")",
        "spark.sql(\"SET CATALOG 'L2'\")",
        "%%sql\nUSE L2",
        "def go():\n    spark.catalog.setCurrentDatabase(\"L2\")\ngo()",
        "for d in [\"LH\", \"L2\"]:\n    spark.catalog.setCurrentDatabase(d)",
    ] {
        for then in [
            USE_IT,
            "spark.sql(\"SELECT Region FROM orders\").show()",
            "%%sql\nSELECT Region FROM orders",
            "spark.read.table(\"orders\").select(\"Region\").show()",
        ] {
            is_in_l2(&format!("{first} / {then}"), &cells(&[first, then]));
        }
    }
}

#[test]
fn a_database_only_known_at_run_time_leaves_names_open() {
    for first in [
        "spark.catalog.setCurrentDatabase(mylib.db())",
        "spark.catalog.setCurrentCatalog(name)",
        "spark.sql(f\"USE {name}\")",
        "q = \"USE \" + name\nspark.sql(q)",
        "spark.sql(\"USE IDENTIFIER(:x)\", args={\"x\": \"L2\"})",
        "if flag:\n    spark.sql(\"USE L2\")",
        "if flag:\n    x = 1\nelse:\n    spark.catalog.setCurrentDatabase(\"L2\")",
        "for d in mylib.names():\n    spark.sql(\"USE L2\")",
        "while more():\n    spark.sql(f\"USE {d}\")",
        "spark.conf.set(\"spark.sql.catalog.spark_catalog.defaultDatabase\", \"L2\")",
        "spark.sql(\"SET spark.sql.defaultCatalog=L2\")",
        "s2 = spark.newSession()\ns2.sql(\"USE L2\")",
        "spark.sql(\"USE L2\")\ns2 = spark.newSession()",
        "mylib.run(spark, \"USE L2\")",
    ] {
        is_open(first, &cells(&[first, USE_IT]));
        is_open(
            first,
            &cells(&[first, "spark.sql(\"SELECT Region FROM orders\").show()"]),
        );
    }
}

/// A folder path has nothing to do with the current database.
#[test]
fn a_path_stays_in_the_lakehouse_the_notebook_has() {
    for path in [
        "Tables/orders",
        "Tables/dbo/orders",
        "/lakehouse/default/Tables/dbo/orders",
    ] {
        let g = cells(&[
            "spark.sql(\"USE L2\")",
            &format!("spark.read.format(\"delta\").load(\"{path}\").select(\"Region\").show()"),
        ]);
        assert_eq!(breaks(&g, "LH.dbo.orders"), 1, "{path}");
        assert_eq!(breaks(&g, "L2.dbo.orders"), 0, "{path}");
    }
}

#[test]
fn a_notebook_run_inside_another_shares_its_database() {
    for h in [
        "spark.sql(\"USE L2\")",
        "spark.catalog.setCurrentDatabase(\"L2\")",
    ] {
        let g = lakes()
            .notebook("H", "LH", &[h])
            .notebook("Nb", "LH", &["%run H", USE_IT])
            .build();
        is_open(h, &g);
        // Two levels down.
        let g = lakes()
            .notebook("H", "LH", &[h])
            .notebook("M", "LH", &["%run H"])
            .notebook("Nb", "LH", &["%run M", USE_IT])
            .build();
        is_open(h, &g);
    }
    // The other way round: its bare names may mean the caller's tables.
    let g = lakes()
        .notebook("H", "L2", &[USE_IT])
        .notebook("Nb", "LH", &["%run H"])
        .build();
    let i = ask(&g, "LH.dbo.orders", "Region");
    assert_eq!(i.count(Effect::Breaks), 0);
    assert_eq!(
        i.open
            .iter()
            .map(|o| (o.reason.id(), &*o.subject))
            .collect::<Vec<_>>(),
        [("ambiguous", "orders")]
    );
    // H, and the notebook that runs it.
    assert_eq!(breaks(&g, "L2.dbo.orders"), 2);
    // The same when a call asks for it, and not when it does not.
    for (args, rows) in [("", 0), (", 90, {\"useRootDefaultLakehouse\": True}", 1)] {
        let g = lakes()
            .notebook("H", "L2", &[USE_IT])
            .notebook(
                "Nb",
                "LH",
                &[&format!("notebookutils.notebook.run(\"H\"{args})")],
            )
            .build();
        assert_eq!(
            ask(&g, "LH.dbo.orders", "Region").open.len(),
            rows,
            "{args}"
        );
    }
}

#[test]
fn a_database_that_was_not_read_is_not_the_default_one() {
    for first in [
        "spark.catalog.setCurrentDatabase(\"L9\")",
        "spark.sql(\"USE L9\")",
        "spark.sql(\"USE L9.dbo\")",
        "spark.sql(\"USE CATALOG L9\")",
    ] {
        let g = cells(&[first, USE_IT]);
        let i = ask(&g, "LH.dbo.orders", "Region");
        assert_eq!(i.count(Effect::Breaks), 0, "{first}");
        assert!(!i.open.is_empty(), "{first}");
        let g = cells(&[first, "spark.table(\"sales\").select(\"Region\").show()"]);
        assert_eq!(
            rows(&ask(&g, "LH.dbo.orders", "Region")).len(),
            1,
            "{first}"
        );
    }
}

/// A name with its schema means as little as one without.
#[test]
fn a_schema_does_not_say_which_lakehouse() {
    for code in [
        "box = mylib.box()\nbox.df = spark.table(\"dbo.orders\")\nbox.df.first()[f\"Reg{x}\"]",
        "spark.table(\"dbo.orders\").createOrReplaceTempView(\"v\")\nspark.sql(\"select struct(*) from v\").collect()",
        "mylib.clean(spark.table(\"dbo.orders\")).count()",
        // `cust` is as unknown, and the column may be in either.
        "c = \"ion\"\nt = spark.table(\"dbo.orders\").join(spark.table(\"cust\"), \"id\")\nt.select(f\"Reg{c}\").show()",
    ] {
        for first in [
            "mylib.run(spark, \"USE L2\")",
            "if flag:\n    spark.sql(\"USE L2\")",
        ] {
            let g = cells(&["import mylib", first, code]);
            for table in ["LH.dbo.orders", "L2.dbo.orders"] {
                assert!(
                    !ask(&g, table, "Region").open.is_empty(),
                    "{first}: {code}: {table}"
                );
            }
        }
    }
}

/// Microsoft's page on `USE` lists Fabric warehouses.
#[test]
fn a_warehouse_script_moves_with_use() {
    let two = |sql: &str| {
        Lab::new()
            .warehouse("WH")
            .warehouse("W2")
            .table("WH.dbo.orders", "id Region")
            .table("W2.dbo.orders", "id Region")
            .sql("WH", &[sql])
            .build()
    };
    for sql in [
        "USE W2;\nSELECT Region FROM dbo.orders",
        "USE W2\nGO\nSELECT Region FROM orders",
        "USE [W2]\nGO\nSET NOCOUNT ON\nGO\nCREATE VIEW dbo.v AS SELECT Region FROM dbo.orders",
        "USE W2\nGO\nCREATE PROCEDURE dbo.p AS\nBEGIN\n  SELECT Region FROM dbo.orders;\nEND",
    ] {
        let g = two(sql);
        assert_eq!(breaks(&g, "W2.dbo.orders"), 1, "{sql}");
        assert_eq!(breaks(&g, "WH.dbo.orders"), 0, "{sql}");
    }
    // Back again.
    let g = two("USE W2\nGO\nSELECT 1\nGO\nUSE WH\nGO\nSELECT Region FROM dbo.orders");
    assert_eq!(breaks(&g, "WH.dbo.orders"), 1);
    // Only when it runs, or not read at all.
    for sql in [
        "IF @x = 1 USE W2;\nSELECT Region FROM dbo.orders",
        "USE $(DatabaseName)\nGO\nCREATE VIEW dbo.v AS SELECT Region FROM dbo.orders",
        "USE [$(DatabaseName)]\nGO\nSELECT Region FROM dbo.orders",
        "USE Other\nGO\nCREATE VIEW dbo.v AS SELECT Region FROM dbo.orders",
    ] {
        let i = ask(&two(sql), "WH.dbo.orders", "Region");
        assert_eq!(i.count(Effect::Breaks), 0, "{sql}");
        assert!(!i.open.is_empty(), "{sql} is silent");
    }
    // What the file makes is made there, and not in its own warehouse.
    let g = two(
        "USE W2\nGO\nCREATE VIEW dbo.v AS SELECT Region FROM dbo.orders\nGO\nSELECT Region FROM dbo.v",
    );
    assert_eq!(breaks(&g, "W2.dbo.v"), 1);
    assert!(super::impact::target(&g, "WH.dbo.v", "Region").is_err());
}

#[test]
fn a_hint_is_no_change_of_database() {
    let g = Lab::new()
        .warehouse("WH")
        .table("WH.dbo.orders", "id Region")
        .sql("WH", &["SELECT Region FROM dbo.orders OPTION (USE HINT ('x'));\nGO\nCREATE VIEW dbo.v AS SELECT Region FROM dbo.orders"])
        .build();
    assert_eq!(breaks(&g, "WH.dbo.orders"), 2);
}

#[test]
fn t_sql_cells_and_connections_move_too() {
    let g = lakes()
        .warehouse("W2")
        .table("W2.dbo.orders", "id Region")
        .notebook(
            "Nb",
            "LH",
            &[
                "%%tsql\nUSE W2;\nSELECT 1",
                "%%tsql\nSELECT Region FROM dbo.orders",
            ],
        )
        .build();
    let i = ask(&g, "W2.dbo.orders", "Region");
    assert_eq!(i.count(Effect::Breaks), 0);
    assert!(!i.open.is_empty());
}

// ---- tables nobody read --------------------------------------------------

const SHORTCUTS: &str = "shortcuts.metadata.json";

#[test]
fn a_column_read_from_a_table_nobody_read_is_listed() {
    let wh = |sql: &[&str]| {
        Lab::new()
            .warehouse("WH")
            .table("WH.dbo.orders", "id Region")
            .sql("WH", sql)
            .build()
    };
    // A database that was not read, and a table its warehouse does not list.
    for (sql, table) in [
        (
            "CREATE VIEW dbo.v AS SELECT Region FROM Old.dbo.sales",
            "Old.dbo.sales.region",
        ),
        (
            "CREATE VIEW dbo.v AS SELECT id FROM Old.dbo.sales WHERE Region = 1",
            "Old.dbo.sales.region",
        ),
        (
            "USE Old\nGO\nCREATE VIEW dbo.v AS SELECT Region FROM dbo.sales",
            "Old.dbo.sales.region",
        ),
        (
            "CREATE VIEW dbo.v AS SELECT Region FROM dbo.sales",
            "WH.dbo.sales.region",
        ),
        (
            "CREATE PROCEDURE dbo.p AS INSERT INTO dbo.sales (Region) SELECT 'x'",
            "WH.dbo.sales.region",
        ),
        (
            "CREATE PROCEDURE dbo.p AS INSERT INTO dbo.sales (Region) SELECT id FROM dbo.orders",
            "WH.dbo.sales.region",
        ),
        (
            "CREATE PROCEDURE dbo.p AS UPDATE dbo.sales SET Region = 1",
            "WH.dbo.sales.region",
        ),
    ] {
        let i = ask(&wh(&[sql]), "WH.dbo.orders", "Region");
        assert_eq!(rows(&i), [table], "{sql}");
        assert!(i.open.is_empty(), "{sql}");
    }
    // Another column, a table that is defined, and one the code makes.
    for sql in [
        "CREATE VIEW dbo.v AS SELECT id FROM Old.dbo.sales",
        "CREATE TABLE dbo.sales (id int, Region int)\nGO\nCREATE VIEW dbo.v AS SELECT Region FROM dbo.sales",
        "CREATE PROCEDURE dbo.p AS SELECT 1 AS Region INTO dbo.sales; SELECT Region FROM dbo.sales;",
    ] {
        assert_eq!(
            rows(&ask(&wh(&[sql]), "WH.dbo.orders", "Region")),
            Vec::<String>::new(),
            "{sql}"
        );
    }
}

#[test]
fn a_lakehouse_without_its_shortcuts_may_hold_the_table_twice() {
    let lab = |parts: &[(&str, &str)]| {
        let mut all = vec![("lakehouse.metadata.json", "{}")];
        all.extend_from_slice(parts);
        Lab::new()
            .lakehouse("LH")
            .def("LH", &[(SHORTCUTS, "[]")])
            .table("LH.dbo.orders", "id Region")
            .lakehouse("L2")
            .def("L2", &all)
            .notebook(
                "Nb",
                "L2",
                &[
                    "spark.table(\"sales\").select(\"Region\").show()",
                    "spark.table(\"sales\").filter(\"Region = 1\").count()",
                ],
            )
            .build()
    };
    let i = ask(&lab(&[]), "LH.dbo.orders", "Region");
    // One row for the table, however often it is read.
    assert_eq!(rows(&i), ["L2.dbo.sales.region"]);
    let row = &i.elsewhere[0];
    assert_eq!((row.count, row.places.len()), (2, 2));
    let i = ask(&lab(&[(SHORTCUTS, "[]")]), "LH.dbo.orders", "Region");
    assert_eq!(rows(&i), Vec::<String>::new());
}

/// Its columns say nothing about where the table is.
#[test]
fn a_table_with_known_columns_may_still_be_a_shortcut() {
    let read = |parts: &[(&str, &str)]| {
        let mut all = vec![("lakehouse.metadata.json", "{}")];
        all.extend_from_slice(parts);
        let g = Lab::new()
            .lakehouse("LH")
            .def("LH", &[(SHORTCUTS, "[]")])
            .table("LH.dbo.orders", "id Region")
            .lakehouse("L2")
            .def("L2", &all)
            .table("L2.dbo.orders_x", "id Region")
            .notebook(
                "Nb",
                "L2",
                &["spark.table(\"orders_x\").select(\"Region\").show()"],
            )
            .build();
        rows(&ask(&g, "LH.dbo.orders", "Region"))
    };
    assert_eq!(read(&[]), ["L2.dbo.orders_x.region"]);
    assert_eq!(read(&[(SHORTCUTS, "[]")]), Vec::<String>::new());
}

#[test]
fn synonyms_of_a_catalog_are_followed() {
    use super::graph::Limits;
    use super::load::{Material, SYNONYMS_SQL, store_sql};
    assert!(SYNONYMS_SQL.starts_with("SELECT") && !SYNONYMS_SQL.contains("--"));
    let row = |a: &str, b: &str, c: &str| {
        [
            Some(a.to_string()),
            Some(b.to_string()),
            Some(c.to_string()),
        ]
    };
    let wh = super::testkit::key("WH");
    let graph = |synonyms| {
        let sql = store_sql(
            &wh,
            vec![row(
                "dbo",
                "v",
                "CREATE VIEW dbo.v AS SELECT Region FROM dbo.[o]]rd]",
            )],
            vec![row("dbo", "orders", "id"), row("dbo", "orders", "Region")],
            synonyms,
        )
        .expect("complete");
        Material {
            items: Lab::new().warehouse("WH").items,
            modules: sql.modules,
            tables: sql.tables,
            ..Material::default()
        }
        .build(Limits::default(), &|| false, &mut |_, _| {})
        .expect("graph")
    };
    for base in [
        "[dbo].[orders]",
        "dbo.orders",
        "[WH].[dbo].[orders]",
        "orders",
    ] {
        let g = graph(Some(vec![row("dbo", "o]rd", base)]));
        assert_eq!(
            labels(&ask(&g, "WH.dbo.orders", "Region"), Effect::Breaks),
            ["WH.dbo.v"],
            "{base}"
        );
    }
    // Refused: the view reads something nobody read, and that is said.
    let i = ask(&graph(None), "WH.dbo.orders", "Region");
    assert_eq!(rows(&i), ["WH.dbo.o]rd.region"]);
    assert!(i.elsewhere.iter().any(|o| o.subject == "sys.synonyms"));
}

// ---- several tables at once ----------------------------------------------

#[test]
fn a_path_with_a_pattern_could_be_any_table_it_fits() {
    let one = |path: &str, table: &str| {
        let g = Lab::new()
            .lakehouse("LH")
            .table("LH.dbo.orders", "id Region")
            .table("LH.dbo.cust", "id Region")
            .notebook(
                "Nb",
                "LH",
                &[&format!(
                    "spark.read.format(\"delta\").load(\"{path}\").count()"
                )],
            )
            .build();
        ask(&g, table, "Region")
            .open
            .iter()
            .map(|o| o.subject.clone())
            .collect::<Vec<_>>()
    };
    let onelake = format!(
        "abfss://{}@onelake.dfs.fabric.microsoft.com/{}/Tables/dbo/",
        super::testkit::WS,
        id("LH")
    );
    for path in [
        "Tables/dbo/*",
        "Tables/*",
        "Tables/dbo",
        "Tables/ord*",
        "Tables/dbo/o?ders",
        "Tables/{orders,returns}",
        "Tables/dbo/[a-z]*",
        "Tables/dbo/orders/*.parquet",
        "Tables/orders/Year=2024",
        "/lakehouse/default/Tables/*",
        &format!("{onelake}*"),
        &format!("{onelake}ord*"),
    ] {
        let rows = one(path, "LH.dbo.orders");
        assert_eq!(rows.len(), 1, "{path}: {rows:?}");
        assert!(rows[0].contains(path), "{path}: {rows:?}");
    }
    for path in [
        "Tables/ord*",
        "Tables/{orders,returns}",
        "Tables/orders/Year=2024",
        "Files/raw/*.csv",
    ] {
        assert_eq!(one(path, "LH.dbo.cust"), Vec::<String>::new(), "{path}");
    }
    // A schema's folder, when a table shows that it is one.
    let g = lakes()
        .table("LH.sales.orders", "id Region")
        .notebook("Nb", "LH", &["spark.read.load(\"Tables/sales\").count()"])
        .build();
    assert_eq!(ask(&g, "LH.sales.orders", "Region").open.len(), 1);
    assert_eq!(ask(&g, "LH.dbo.orders", "Region").open.len(), 0);
    // In SQL too.
    let g = cells(&["spark.sql(\"SELECT * FROM delta.`Tables/dbo/*`\").count()"]);
    assert_eq!(ask(&g, "LH.dbo.orders", "Region").open.len(), 1);
    let g = cells(&["spark.sql(\"SELECT Region FROM delta.`Tables/dbo/orders`\").show()"]);
    assert_eq!(breaks(&g, "LH.dbo.orders"), 1);
}

/// Code no reader follows, with a path that takes in the table.
#[test]
fn a_pattern_in_any_code_is_listed() {
    for code in [
        "import duckdb\nc = duckdb.connect()\nc.execute(\"select * from delta_scan('/lakehouse/default/Tables/dbo/*')\").df()",
        "import polars as pl\npl.scan_parquet(\"/lakehouse/default/Tables/*/*.parquet\").collect()",
        "import polars as pl\npl.read_delta(\"/lakehouse/default/Tables/dbo\").to_pandas()",
        "notebookutils.fs.cp(\"Tables/dbo\", \"Files/backup\", True)",
        "sc.textFile(\"Tables/*\").count()",
        "spark.readStream.format(\"delta\").load(\"Tables/*\").writeStream.toTable(\"z\")",
        "from deltalake import DeltaTable\nDeltaTable(\"/lakehouse/default/Tables/dbo/*\").to_pandas()",
        "spark.read.option(\"recursiveFileLookup\", \"true\").parquet(\"Tables\").count()",
        "class A:\n    def __init__(self):\n        self.df = spark.read.load(\"Tables\")",
        "class A:\n    def __init__(self):\n        self.df = spark.read.load('Tables/ord*')",
        "x.run(\"abfss://ws@onelake.dfs.fabric.microsoft.com/LH.Lakehouse/Tables/*\")",
    ] {
        let i = ask(&cells(&[code]), "LH.dbo.orders", "Region");
        assert_eq!(i.open.len(), 1, "{code}: {:?}", i.open);
    }
    for code in [
        "# all of Tables/* is copied",
        "sc.textFile(\"Tables/cust*\").count()",
        "sc.textFile(\"abfss://ws@onelake.dfs.fabric.microsoft.com/L2.Lakehouse/Tables/*\").count()",
    ] {
        let i = ask(&cells(&[code]), "LH.dbo.orders", "Region");
        assert_eq!(i.open, Vec::new(), "{code}");
    }
}

#[test]
fn patterns_match_as_paths_do() {
    for (pattern, name, want) in [
        ("*", "orders", true),
        ("ord*", "orders", true),
        ("*ers", "orders", true),
        ("o*d*s", "orders", true),
        ("o*x*s", "orders", false),
        ("order?", "orders", true),
        ("order", "orders", false),
        ("{orders,cust}", "cust", true),
        ("{orders,cust}", "stores", false),
        ("a{b,{c,d}}e", "ade", true),
        ("[a-o]rders", "orders", true),
        ("{orders", "cust", true),
        ("", "", true),
    ] {
        assert_eq!(glob(pattern, name), want, "{pattern} {name}");
    }
    // Does not blow up, and says yes when it gives up.
    assert!(glob(&"{a,b}".repeat(40), "x"));
    assert!(!glob(&"*a".repeat(200), &"b".repeat(400)));
}

#[test]
fn a_mounted_path_is_not_the_own_lakehouse() {
    for code in [
        "import pandas as pd\npd.read_parquet(\"/m/Tables/orders\")[\"Region\"].sum()",
        "import pandas as pd\npd.read_parquet(\"/synfs/notebook/123/m/Tables/dbo/orders\")[\"Region\"].sum()",
        "spark.read.load(\"file:/synfs/notebook/1/m/Tables/orders\").select(\"Region\").show()",
    ] {
        is_open(code, &cells(&[code]));
    }
    let code = "import os\nimport pandas as pd\nos.chdir(\"/lakehouse/default/Tables\")\npd.read_parquet(\"orders\")[\"Region\"].sum()";
    let i = ask(&cells(&[code]), "LH.dbo.orders", "Region");
    assert!(!i.open.is_empty());
}

// ---- smaller ones --------------------------------------------------------

#[test]
fn names_from_a_module_nobody_read_are_said() {
    let said = |module: &str| {
        let g = cells(&[&format!("from {module} import *\nx = 1")]);
        ask(&g, "LH.dbo.orders", "Region").elsewhere.len()
    };
    assert_eq!(said("mylib"), 1);
    assert_eq!(said("pyspark.sql.functions"), 0);
    assert_eq!(said("delta.tables"), 0);
}

#[test]
fn a_row_names_the_column_when_its_code_is_cut() {
    let long = "x".repeat(400);
    let g = cells(&[&format!(
        "spark.sql(f\"select '{long}' {{a}}, Region from orders\").show()"
    )]);
    let i = ask(&g, "LH.dbo.orders", "Region");
    assert!(!i.open.is_empty());
    assert!(
        i.open.iter().all(|o| o.subject.contains("Region")),
        "{:?}",
        i.open
    );
}

/// `kernel_info` has a `name` in every notebook.
#[test]
fn a_notebooks_own_settings_are_no_column() {
    let g = Lab::new()
        .lakehouse("LH")
        .table("LH.dbo.orders", "id Name")
        .notebook("Nb", "LH", &["x = 1"])
        .build();
    let i = ask(&g, "LH.dbo.orders", "Name");
    assert_eq!(i.open, Vec::new());
}

#[test]
fn a_users_json_is_searched_for_every_name() {
    for column in ["Region", "Name", "Status", "Value"] {
        let g = Lab::new()
            .lakehouse("LH")
            .table("LH.dbo.orders", &format!("id {column}"))
            .item(ItemType::SparkJobDefinition, "Job")
            .def(
                "Job",
                &[("Files/map.json", &format!("{{\"{column}\": \"nm\"}}"))],
            )
            .build();
        assert_eq!(ask(&g, "LH.dbo.orders", column).open.len(), 1, "{column}");
    }
}

#[test]
fn text_that_may_change_the_database_is_told_from_prose() {
    for text in [
        "USE L2",
        "spark.sql(\"USE L2\")",
        "spark.sql('use database `L2`;')",
        "# MAGIC %%sql\n# MAGIC USE L2\n",
        "q = \"USE \" + name",
        "f\"USE {name}\"",
        "x.setCurrentDatabase(n)",
        "\"source\": [\"USE L2\\n\", \"SELECT 1\"]",
    ] {
        assert!(may_move(text), "{text}");
    }
    for text in [
        "log.info(\"Use default lakehouse for this\")",
        "# use L2",
        "used = 1",
        "because we use it",
        "x = reuse (1)",
        "select * from t",
    ] {
        assert!(!may_move(text), "{text}");
    }
}
