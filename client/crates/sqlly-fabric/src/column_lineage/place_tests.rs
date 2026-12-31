//! Every place a name is written stands for itself: one that was followed
//! says nothing about the one next to it.

use super::graph::UnknownReason;
use super::impact::Effect;
use super::net_tests::Want::{Breaks, Changes, Noted};
use super::net_tests::{check, got, lake, nb, wh};
use super::testkit::{Lab, ask, labels};
use crate::model::ItemType;

// ---- whole rows ----------------------------------------------------------

#[test]
fn a_star_in_a_function_reads_every_column() {
    check(
        &[
            (
                "CREATE VIEW dbo.v AS SELECT id, BINARY_CHECKSUM(*) h FROM dbo.orders",
                Changes,
            ),
            (
                "CREATE VIEW dbo.v AS SELECT CHECKSUM(*) h FROM dbo.orders",
                Changes,
            ),
            (
                "CREATE PROCEDURE dbo.p AS SELECT CHECKSUM_AGG(BINARY_CHECKSUM(*)) FROM dbo.orders",
                Changes,
            ),
        ],
        wh,
    );
    let frame = |code: &str| nb(&format!("df = spark.table('orders')\n{code}"));
    check(
        &[
            (
                "spark.sql(\"select xxhash64(*) h from orders\").show()",
                Changes,
            ),
            (
                "spark.sql(\"select id, xxhash64(*) h from orders\").select('id').show()",
                Changes,
            ),
            (
                "spark.sql(\"select count(distinct *) n from orders\").show()",
                Changes,
            ),
            (
                "spark.sql(\"select struct(o.*) s from orders o\").show()",
                Noted,
            ),
            (
                "df.selectExpr('id', \"md5(concat_ws('|', *)) h\").show()",
                Changes,
            ),
            (
                "from pyspark.sql.functions import *\ndf.select(sha2(to_json(struct('*')), 256)).show()",
                Changes,
            ),
            (
                "from pyspark.sql.functions import *\ndf.select(countDistinct('*')).show()",
                Changes,
            ),
        ],
        frame,
    );
}

#[test]
fn rows_compared_as_a_whole_read_every_column() {
    check(
        &[
            ("df.distinct().count()", Changes),
            ("df.dropDuplicates().select('id').show()", Changes),
            ("df.drop_duplicates().select('id').show()", Changes),
            ("df.dropna().select('id').show()", Changes),
            ("df.na.drop().select('id').show()", Changes),
            ("df.dropna('all').select('id').show()", Changes),
            (
                "df.distinct().select('id').write.saveAsTable('ids')",
                Changes,
            ),
            ("df.subtract(spark.table('orders')).count()", Changes),
            (
                "df.withColumn('n', df.id).distinct().select('n').show()",
                Changes,
            ),
        ],
        |code| nb(&format!("df = spark.table('orders')\n{code}")),
    );
}

#[test]
fn a_count_of_rows_reads_no_column() {
    for g in [
        nb("spark.table('orders').count()"),
        nb("spark.sql('select count(*) from orders').show()"),
        wh("CREATE VIEW dbo.v AS SELECT COUNT(*) n FROM dbo.orders"),
        nb("spark.table('orders').dropDuplicates(['id']).select('id').show()"),
    ] {
        let i = ask(&g, "dbo.orders", "Region");
        assert_eq!(got(&i), None, "{:?} {:?}", i.hits, i.open);
    }
}

#[test]
fn an_answer_does_not_hide_the_table_elsewhere_in_the_item() {
    let g = lake()
        .notebook(
            "Nb",
            "LH",
            &[
                "spark.table('orders').select('Region').show()",
                "import mylib\nmylib.export('orders')",
            ],
        )
        .build();
    let i = ask(&g, "dbo.orders", "Region");
    assert_eq!(i.count(Effect::Breaks), 1);
    assert_eq!(i.open.len(), 1, "{:?}", i.open);
    assert_eq!(i.open[0].reason, UnknownReason::TableMentioned);
    assert!(i.open[0].subject.contains("export"), "{:?}", i.open);
}

// ---- one place, one name -------------------------------------------------

/// The rows that say a place of the code is not explained.
fn noted(code: &str) -> usize {
    let g = Lab::new()
        .lakehouse("LH")
        .table("LH.dbo.orders", "id Region amt")
        .table("LH.dbo.cust", "id Region")
        .notebook("Nb", "LH", &[code])
        .build();
    ask(&g, "dbo.orders", "Region").open.len()
}

#[test]
fn a_followed_name_does_not_speak_for_the_one_next_to_it() {
    let two =
        "import mylib\na = spark.table('cust').toPandas()\nb = mylib.sales(spark).toPandas()\n";
    for code in [
        "x = a['Region'].isin(b['Region'])",
        "x = a['Region'].isin(\n    b['Region'])",
        "x = a[a['Region'].isin(b['Region'])]",
        "print((a['Region'] == b['Region']).all())",
        "missing = set(a['Region']) - set(b['Region'])",
        "a['Region'] = b['Region']",
        "print(a.Region, b.Region)",
        "x = a.merge(b, on='Region')",
    ] {
        assert!(noted(&format!("{two}{code}")) > 0, "{code}");
    }
    let frames = "import mylib\na = spark.table('cust')\nb = mylib.sales(spark)\n";
    for code in [
        "a.select('Region').subtract(b.select('Region')).show()",
        "(a.select('Region')\n  .subtract(b.select('Region'))).show()",
        "c = 'Region'\na.select(c).show(); b.select(c).show()",
        "a.select('Region').show(); mylib.f('Region')",
    ] {
        assert!(noted(&format!("{frames}{code}")) > 0, "{code}");
    }
}

#[test]
fn names_that_are_all_followed_leave_no_note() {
    for code in [
        "a = spark.table('cust')\nb = spark.table('cust')\na.select('Region').subtract(b.select('Region')).show()",
        "c = 'Region'\nspark.table('cust').select(c).filter(c + ' = 1').show()",
        "Region = 'x'\nprint(Region, Region)",
        "a = spark.table('cust').toPandas()\nprint(a['Region'], a.Region, a[['Region', 'id']])",
        "spark.sql(\"select Region, upper(Region) as Region from cust where Region > '' group by Region\").show()",
        "for c in ['id', 'Region']:\n    spark.table('cust').select(c).show()",
        "cols = ['id', 'Region']\nspark.table('cust').select(*cols).show()\nspark.table('cust').select(cols).show()",
        "from pyspark.sql.functions import col\nspark.table('cust').withColumn('Region', col('Region') + 1).groupBy('Region').count().show()",
    ] {
        assert_eq!(noted(code), 0, "{code}");
    }
}

// ---- loops ---------------------------------------------------------------

#[test]
fn what_a_loop_leaves_is_what_the_next_round_starts_with() {
    let cases = [
        "import mylib\nd = spark.table('cust')\nwhile d.count() > 0:\n    d.select('Region').show()\n    d = mylib.next_batch(spark)",
        "import mylib\nd = spark.table('cust')\nfor i in range(3):\n    d.select('Region').show()\n    d = mylib.next_batch(spark)",
    ];
    for code in cases {
        assert!(noted(code) > 0, "{code}");
    }
    check(
        &[
            (
                "d = spark.table('cust')\nwhile more():\n    d.select('Region').show()\n    d = spark.table('orders')",
                Noted,
            ),
            (
                "a = spark.table('cust')\nb = spark.table('cust')\nfor i in range(9):\n    a.select('Region').show()\n    a = b\n    b = spark.table('orders')",
                Noted,
            ),
            (
                "t = 'cust'\nfor i in range(3):\n    spark.table(t).select('Region').show()\n    t = 'orders'",
                Noted,
            ),
            (
                "c = 'id'\nwhile more():\n    spark.table('orders').select(c).show()\n    c = 'Region'",
                Noted,
            ),
            (
                "df = spark.table('orders')\nwhile more():\n    df = df.filter('id > 1')\ndf.select('Region').show()",
                Breaks,
            ),
        ],
        |code| {
            Lab::new()
                .lakehouse("LH")
                .table("LH.dbo.orders", "id Region amt")
                .table("LH.dbo.cust", "id Region")
                .notebook("Nb", "LH", &[code])
                .build()
        },
    );
}

// ---- spelling ------------------------------------------------------------

#[test]
fn a_name_is_found_however_it_is_spelled() {
    check(
        &[
            ("f('Reg' 'ion')", Noted),
            ("f('Reg' + 'ion')", Noted),
            ("f('Reg\\\nion')", Noted),
            ("f('\\x52egion')", Noted),
            ("f('\\122egion')", Noted),
            ("f('\\U00000052egion')", Noted),
            ("f('\\N{LATIN CAPITAL LETTER R}egion')", Noted),
            (
                "f('\u{ff32}\u{ff45}\u{ff47}\u{ff49}\u{ff4f}\u{ff4e}')",
                Noted,
            ),
            ("spark.table('orders').select('Reg' 'ion').show()", Breaks),
            (
                "spark.table('orders').select('Reg'\n  'ion').show()",
                Breaks,
            ),
        ],
        nb,
    );
    // Composed and decomposed forms of one name.
    let g = Lab::new()
        .lakehouse("LH")
        .table("LH.dbo.orders", "id R\u{e9}gion")
        .notebook("Nb", "LH", &["f('Re\u{301}gion')"])
        .build();
    let i = ask(&g, "dbo.orders", "R\u{e9}gion");
    assert_eq!(got(&i), Some(Noted), "{:?}", i.open);
}

#[test]
fn dropping_a_column_that_may_be_missing_is_no_break() {
    let head = "pdf = spark.table('orders').toPandas()\n";
    let i = ask(
        &nb(&format!(
            "{head}x = pdf.drop(columns=['Region'], errors='ignore')"
        )),
        "dbo.orders",
        "Region",
    );
    assert_eq!(i.count(Effect::Breaks), 0, "{:?}", i.hits);
    let i = ask(
        &nb(&format!("{head}x = pdf.drop(columns=['Region'])")),
        "dbo.orders",
        "Region",
    );
    assert_eq!(i.count(Effect::Breaks), 1);
}

#[test]
fn a_view_dropped_later_in_the_same_file_is_gone() {
    let make = "CREATE VIEW dbo.v AS SELECT Region FROM dbo.orders";
    for (sql, breaks) in [
        (format!("{make}\nGO\nDROP VIEW dbo.v"), 0),
        (format!("{make}\nGO\nDROP VIEW IF EXISTS dbo.v;"), 0),
        (format!("DROP VIEW IF EXISTS dbo.v\nGO\n{make}"), 1),
        (format!("{make}\nGO\nDROP VIEW dbo.v\nGO\n{make}"), 1),
        (format!("{make}\nGO\nDROP VIEW dbo.other"), 1),
    ] {
        let i = ask(&wh(&sql), "dbo.orders", "Region");
        assert_eq!(i.count(Effect::Breaks), breaks, "{sql}");
    }
}

// ---- noise ---------------------------------------------------------------

#[test]
fn a_word_of_the_file_format_is_not_a_mention() {
    let page = r#"{"$schema": "x", "name": "pg0", "displayName": "Page", "height": 720}"#;
    let g = Lab::new()
        .lakehouse("LH")
        .table("LH.dbo.orders", "id Name")
        .item(ItemType::Report, "Rep")
        .def("Rep", &[("definition/pages/a/page.json", page)])
        .build();
    assert!(ask(&g, "dbo.orders", "Name").open.is_empty());
    // The same word as a value, or as a key someone chose, is.
    for part in [
        r#"{"name": "pg0", "displayName": "Name"}"#,
        r#"{"name": "pg0", "a": {"Property": "Name"}}"#,
        r#"{"name": "pg0", "parameters": {"Name": 1}}"#,
    ] {
        let g = Lab::new()
            .lakehouse("LH")
            .table("LH.dbo.orders", "id Name")
            .item(ItemType::Report, "Rep")
            .def("Rep", &[("definition/pages/a/page.json", part)])
            .build();
        assert_eq!(ask(&g, "dbo.orders", "Name").open.len(), 1, "{part}");
    }
}

#[test]
fn what_only_comments_say_comes_last_in_one_row() {
    let g = lake()
        .notebook(
            "A",
            "LH",
            &["# Region is old\n# drop Region some day\nprint('x')"],
        )
        .notebook("B", "LH", &["f('Region')  # Region"])
        .notebook("C", "LH", &["# reads orders\nprint(1)"])
        .build();
    let i = ask(&g, "dbo.orders", "Region");
    let rows: Vec<(&str, usize)> = i.open.iter().map(|o| (o.reason.id(), o.count)).collect();
    assert_eq!(
        rows,
        [
            ("mentioned", 1),
            ("only_in_comments", 2),
            ("only_in_comments", 1),
            ("only_in_comments", 1),
        ],
        "{:?}",
        i.open
    );
}

#[test]
fn a_comment_next_to_followed_code_is_not_listed() {
    let g =
        nb("# the Region of each order\nspark.table('orders').select('Region').show()  # Region");
    let i = ask(&g, "dbo.orders", "Region");
    assert_eq!(labels(&i, Effect::Breaks).len(), 1);
    assert!(
        i.open.iter().all(|o| o.reason.id() == "only_in_comments"),
        "{:?}",
        i.open
    );
}

// ---- a folder ------------------------------------------------------------

struct Folder(std::path::PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sqlly-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
        let p = self.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, bytes).expect("write");
    }

    fn read(&self) -> super::graph::ColumnGraph {
        let folder = crate::git_diff::read_local_git_folder(&self.0).expect("folder");
        super::load::Material::from_git(folder, "repo")
            .build(super::graph::Limits::default(), &|| false, &mut |_, _| {})
            .expect("graph")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn files_outside_items_are_searched_or_listed_as_not_read() {
    let dir = Folder::new("loose");
    let platform = |t: &str| format!(r#"{{"metadata": {{"type": "{t}"}}, "config": {{}}}}"#);
    dir.write("Wh.Warehouse/.platform", platform("Warehouse"));
    dir.write(
        "Wh.Warehouse/t.sql",
        "CREATE TABLE dbo.orders (id int, Region varchar(9))",
    );
    dir.write("scripts/load.sql", "SELECT Region FROM dbo.orders\r\n");
    dir.write("src/job.py", "x = 'nothing here'");
    dir.write(
        "nb/loose.ipynb",
        r#"{"cells": [{"cell_type": "code", "source": ["f('Region')"]}]}"#,
    );
    dir.write("config/map.yml", "columns:\n  - Region\n");
    dir.write("README.md", "How to deploy.");
    dir.write("lib/tool.whl", b"PK\x03\x04\x00\xff");
    // A workbook is a zip.
    dir.write(
        "map.xlsx",
        b"PK\x03\x04\x14\x00\x06\x00\x08\x00\x00\x00!\x00xl/Region",
    );
    dir.write("logo.png", b"\x89PNG\x00");
    dir.write(".git/COMMIT_EDITMSG", "Region");
    let i = ask(&dir.read(), "dbo.orders", "Region");
    let mut rows: Vec<&str> = i.open.iter().map(|o| o.label.as_str()).collect();
    rows.sort_unstable();
    rows.dedup();
    assert_eq!(
        rows,
        ["config/map.yml", "nb/loose.ipynb", "scripts/load.sql"],
        "{:?}",
        i.open
    );
    let not_read: Vec<&str> = i
        .coverage
        .not_read
        .iter()
        .map(|(p, _)| p.as_str())
        .collect();
    assert_eq!(
        not_read,
        [
            "lib/tool.whl",
            "map.xlsx",
            "nb/loose.ipynb",
            "scripts/load.sql",
            "src/job.py"
        ]
    );
}

#[test]
fn an_item_inside_a_folder_named_like_one_is_read() {
    let dir = Folder::new("nested");
    let platform = |t: &str| format!(r#"{{"metadata": {{"type": "{t}"}}, "config": {{}}}}"#);
    dir.write(
        "Old.Warehouse/Wh.Warehouse/.platform",
        platform("Warehouse"),
    );
    dir.write(
        "Old.Warehouse/Wh.Warehouse/t.sql",
        "CREATE TABLE dbo.orders (id int, Region varchar(9))\nGO\nCREATE VIEW dbo.v AS SELECT Region FROM dbo.orders",
    );
    let i = ask(&dir.read(), "dbo.orders", "Region");
    assert_eq!(labels(&i, Effect::Breaks), ["Wh.dbo.v"]);
    assert_eq!(i.coverage.not_read.len(), 1);
    assert_eq!(i.coverage.not_read[0].0, "Old.Warehouse");
}

#[test]
fn more_tables_than_are_searched_for_are_counted() {
    let views = |n: usize| {
        let sql: Vec<String> = (0..n)
            .map(|i| format!("CREATE VIEW dbo.v{i} AS SELECT Region AS c{i} FROM dbo.orders"))
            .collect();
        let i = ask(&wh(&sql.join("\nGO\n")), "dbo.orders", "Region");
        let limits = i.open.iter().filter(|o| o.reason == UnknownReason::Limit);
        limits.map(|o| o.count).sum::<usize>()
    };
    assert_eq!((views(150), views(230)), (0, 31));
}

#[test]
fn more_ways_to_use_a_whole_row_are_not_silent() {
    let head = "from pyspark.sql import functions as F\ndf = spark.table('orders')\nother = spark.table('cust')\nspark.table('orders').count()\n";
    let mut silent = Vec::new();
    for code in [
        "df.select(F.xxhash64(*df.columns)).count()",
        "df.select(F.concat_ws('|', *[F.col(c) for c in df.columns])).count()",
        "df.select(F.hash('*')).count()",
        "df.select(F.md5(F.to_json(F.struct(*df.columns)))).count()",
        "df.intersect(df.limit(3)).count()",
        "df.exceptAll(df.limit(3)).count()",
        "df.union(df).distinct().count()",
        "df.select('id').join(df.distinct(), 'id').count()",
        "df.describe().show()",
        "df.summary().show()",
        "df.toJSON().first()",
        "df.na.drop(how='any').count()",
        "df.dropna(thresh=2).count()",
        "df.dropDuplicates(subset=None).count()",
        "df.toPandas().drop_duplicates().shape",
        "df.toPandas().dropna().shape",
        "df.toPandas().duplicated().sum()",
        "df.toPandas().equals(1)",
        "df.rdd.map(hash).sum()",
        "len(set(df.collect()))",
        "spark.sql('select distinct * from orders').count()",
        "spark.sql('select count(distinct o.*) from orders o').show()",
        "spark.sql('select md5(concat_ws(\"|\", *)) from orders').count()",
        "spark.sql('select id from (select * from orders intersect select * from orders) q').count()",
        "df.selectExpr('count(distinct *)').show()",
        "df.selectExpr('hash(*) as h').agg(F.sum('h')).show()",
        "df.agg(F.countDistinct('*')).show()",
        "df.agg(F.expr('count(distinct *)')).show()",
    ] {
        let g = lake()
            .table("LH.dbo.cust", "id Region")
            .notebook("Nb", "LH", &[&format!("{head}{code}")])
            .build();
        let i = ask(&g, "dbo.orders", "Region");
        if got(&i).is_none() {
            silent.push(code);
        }
    }
    assert!(silent.is_empty(), "{silent:#?}");
}

#[test]
fn loops_of_every_shape_carry_their_values() {
    let mut silent = Vec::new();
    for code in [
        "for a in x():\n    for b in y():\n        d.select(c).show()\n        d = spark.table('orders')",
        "for a in x():\n    for b in y():\n        d.select(c).show()\n    d = spark.table('orders')",
        "while True:\n    d.select(c).show()\n    if done():\n        break\n    d = spark.table('orders')",
        "for a in x():\n    if first():\n        d = spark.table('orders')\n        continue\n    d.select(c).show()",
        "s = {'d': d}\nfor a in x():\n    s['d'].select(c).show()\n    s[a] = spark.table('orders')",
        "s = [d]\nfor a in x():\n    s[0].select(c).show()\n    s[a] = spark.table('orders')",
        "s = holder()\ns.d = d\nfor a in x():\n    s.d.select(c).show()\n    s.d = spark.table('orders')",
        "s = holder()\nfor a in x():\n    s.d['k'] = spark.table('orders')\ns.d['k'].select(c).show()",
        "for a in ['1', '2']:\n    d.select(c).show()\n    d = spark.table('orders')",
        "for a in x():\n    try:\n        d.select(c).show()\n    finally:\n        d = spark.table('orders')",
        "def use(f):\n    f.select(c).show()\nfor a in x():\n    use(d)\n    d = spark.table('orders')",
        "s = {'d': d}\nfor a in x():\n    s['d'].select(c).show()\n    s['d'] = spark.table('orders')",
        "d.createOrReplaceTempView('v')\nfor a in x():\n    spark.sql(f'select {c} from v').show()\n    spark.table('orders').createOrReplaceTempView('v')",
        "t = 'cust'\nfor a in x():\n    spark.sql(f'select {c} from {t}').show()\n    t = 'orders'",
        "e = d\nf = d\ng = d\nfor a in x():\n    d.select(c).show()\n    d = e\n    e = f\n    f = g\n    g = spark.table('orders')",
        "with open('x') as h:\n    while h:\n        d.select(c).show()\n        d = spark.table('orders')",
        "def run():\n    d = spark.table('cust')\n    while more():\n        d.select(c).show()\n        d = spark.table('orders')\nrun()",
        "l = [d]\nfor a in x():\n    l[0].select(c).show()\n    l.append(spark.table('orders'))\n    l[0] = l[-1]",
    ] {
        // The name is put together, so the text search cannot help, and the
        // count keeps the opened table from being listed by itself.
        let head =
            "p = 'ion'\nc = f'Reg{p}'\nspark.table('orders').count()\nd = spark.table('cust')\n";
        let g = lake()
            .table("LH.dbo.cust", "id Region")
            .notebook("Nb", "LH", &[&format!("{head}{code}")])
            .build();
        let i = ask(&g, "dbo.orders", "Region");
        if got(&i).is_none() {
            silent.push(code);
        }
    }
    assert!(silent.is_empty(), "{silent:#?}");
}

#[test]
fn an_unknown_side_is_listed_next_to_a_known_one() {
    let head = "import mylib\na = spark.table('cust')\nb = mylib.sales(spark)\n";
    for code in [
        "a.join(b, a.Region == b.Region).count()",
        "a.join(b, a['Region'] == b['Region'], 'left').select('id').show()",
        "a.join(b, 'Region').count()",
        "a.union(b.select('Region')).select('Region').show()",
        "x = {'k': a.select('Region'), 'l': b.select('Region')}",
        "a.select('Region').show(), b.select('Region').show()",
        "print(a.first()['Region'], b.first()['Region'])",
        "a.filter(a.Region.isin([r.Region for r in b.collect()])).show()",
        "a.filter('Region = 1').show(); b.filter('Region = 1').show()",
    ] {
        assert!(noted(&format!("{head}{code}")) > 0, "{code}");
    }
}

/// Found by the long random run.
#[test]
fn programs_the_random_run_found_are_not_silent() {
    let mut silent = Vec::new();
    for code in [
        "def tmp51(): return spark.table('orders')\ndf52 = 'ion'\nspark.table('orders').count()\n(tmp51()).transform(mylib.clean).transform(mylib.clean).filter(f'Reg{df52}' + ' = 1').count()",
        "def tmp51(d): return d.filter('id > 0')\ntmp52 = spark.table('cust')\nif flag:\n    tmp52 = tmp51(spark.read.format('delta').load('Tables/orders'))\nx53 = ['id', 'Reg' + 'ion']\ntmp52.transform(mylib.clean).join(spark.table('cust'), x53[1]).count()\nprint('x')",
        "def df51(d): return d.filter('id > 0')\nx52 = spark.table('cust')\nif flag:\n    x52 = df51(spark.read.parquet('Tables/orders'))\norders53 = 'ion'\nif flag:\n    z = spark.sql('select Region from cust').collect()\nelse:\n    y = mylib.clean(x52).filter(f'Reg{orders53}' + ' = 1').count()",
        "a = spark.table('cust')
if flag:
    a = spark.table('orders').filter('id > 1')
p = 'ion'
spark.table('orders').count()
a.union(a).filter(f'Reg{p}' + ' = 1').count()",
        "a = spark.table('cust')
if flag:
    a = spark.table('orders').filter('id > 1')
p = 'ion'
spark.table('orders').count()
mylib.load().join(a, 'id').filter(f'Reg{p}' + ' = 1').count()",
        "a = spark.table('cust')
if flag:
    a = spark.table('orders').filter('id > 1')
p = 'ion'
spark.table('orders').count()
mylib.load().unionByName(a).filter(f'Reg{p}' + ' = 1').count()",
    ] {
        let g = lake()
            .table("LH.dbo.cust", "id Region")
            .notebook("Nb", "LH", &[code])
            .build();
        let i = ask(&g, "dbo.orders", "Region");
        if got(&i).is_none() {
            silent.push(code);
        }
    }
    assert!(silent.is_empty(), "{silent:#?}");
}

#[test]
fn code_that_is_not_followed_takes_along_what_it_names() {
    let mut silent = Vec::new();
    for code in [
        "class C:\n    def __init__(self):\n        self.df = d\nC().df.select(c).show()",
        "class C:\n    def run(self):\n        return e.select(c)\ne = d\nC().run()",
        "class C:\n    def run(self):\n        return load().select(c)\ndef load():\n    return d\nC().run()",
        "def go():\n    d.select(c).show()\nmylib.run(go)",
        "mylib.run(lambda: d.select(c).show())",
        "def go():\n    inner()\ndef inner():\n    d.select(c).show()\nmylib.run({'job': go})",
        "def never_called():\n    d.select(c).show()",
        "d.createOrReplaceTempView('v')\nspark.sql('select struct(*) from v').show()",
        "d.createOrReplaceTempView('v')\nx = spark.sql('select struct(q.*) q from v q')\nx.count()",
        "d.createOrReplaceTempView('v')\nspark.sql('create or replace temp view w as select struct(*) s from v')\nspark.sql('select * from w').show()",
        "d.createOrReplaceTempView('v')\ndef go():\n    spark.sql(f'select {c} from v').show()\nmylib.run(go)",
        "d.createOrReplaceTempView('v')\nclass C:\n    def run(self):\n        spark.sql(f'select {c} from v').show()\nC().run()",
        "d.selectExpr('struct(*) as s').show()",
        "d.selectExpr('id', 'transform(array(struct(*)), x -> x) as s').show()",
    ] {
        let head =
            "p = 'ion'\nc = f'Reg{p}'\nspark.table('orders').count()\nd = spark.table('orders')\n";
        let g = lake()
            .notebook("Nb", "LH", &[&format!("{head}{code}")])
            .build();
        let i = ask(&g, "dbo.orders", "Region");
        if got(&i).is_none() {
            silent.push(code);
        }
    }
    assert!(silent.is_empty(), "{silent:#?}");
}
