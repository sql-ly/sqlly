//! Small programs put together at random that are known to use one column.
//! Whatever shape they take, the answer must say more with the use than
//! without it. Seeds are fixed, so a failure repeats.

use super::graph::ColumnGraph;
use super::impact::{Effect, Impact};
use super::testkit::{Lab, ask, id};
use crate::model::ItemType;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 20) % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }
}

/// Everything an answer says about the column, leaving out comments.
fn says(i: &Impact) -> usize {
    let rows: usize = i
        .open
        .iter()
        .filter(|o| o.reason.id() != "only_in_comments")
        .map(|o| o.count)
        .sum();
    i.count(Effect::Breaks) + i.count(Effect::Changes) + rows
}

fn lake() -> Lab {
    Lab::new()
        .lakehouse("LH")
        .table("LH.dbo.orders", "id Region amt")
        .table("LH.dbo.cust", "id Region")
        .table("LH.dbo.other", "id z")
}

// ---- notebooks -----------------------------------------------------------

/// Code of one notebook: what comes before, and one expression.
#[derive(Default)]
struct Code {
    before: Vec<String>,
    names: usize,
}

impl Code {
    fn var(&mut self, r: &mut Rng) -> String {
        self.names += 1;
        let stem = r.pick(&["df", "a", "tmp", "result", "orders", "region", "x"]);
        format!("{stem}{}", self.names)
    }

    fn line(&mut self, l: String) {
        self.before.push(l);
    }

    /// The column's name, spelled some way.
    fn column(&mut self, r: &mut Rng) -> String {
        let plain = r.pick(&[
            "'Region'",
            "\"Region\"",
            "'region'",
            "'REGION'",
            "'Reg' 'ion'",
            "'Reg' + 'ion'",
            "'\\x52egion'",
            "' Region '.strip()",
            "'''Region'''",
            "u'Region'",
        ]);
        match r.below(5) {
            0 => {
                let v = self.var(r);
                self.line(format!("{v} = {plain}"));
                v
            }
            1 => {
                let v = self.var(r);
                self.line(format!("{v} = ['id', {plain}]"));
                format!("{v}[1]")
            }
            2 => {
                let v = self.var(r);
                self.line(format!("{v} = {{'k': {plain}}}"));
                format!("{v}['k']")
            }
            3 => {
                let v = self.var(r);
                self.line(format!("{v} = 'ion'"));
                format!("f'Reg{{{v}}}'")
            }
            _ => plain.to_string(),
        }
    }

    /// An expression that is `table` as a frame.
    fn frame(&mut self, table: &str, r: &mut Rng) -> String {
        let mut e = match r.below(13) {
            9 => format!("spark.sql('select * from delta.`Tables/{table}`')"),
            // Paths that take in this table and maybe others.
            10 | 11 => {
                let stem = &table[..3];
                let path = r
                    .pick(&[
                        "Tables/*",
                        "Tables/dbo/*",
                        "Tables/STEM*",
                        "Tables/dbo/STEM*",
                        "Tables/{TABLE,other}",
                        "Tables/TABLE/*.parquet",
                        "Tables/dbo/TABLE/id=1",
                        "/lakehouse/default/Tables/*",
                        "Tables",
                    ])
                    .replace("STEM", stem)
                    .replace("TABLE", table);
                format!("spark.read.format('delta').load('{path}')")
            }
            12 => format!("pandas.read_parquet('/m/Tables/{table}')"),
            0 => format!("spark.table('{table}')"),
            1 => format!("spark.read.table('dbo.{table}')"),
            2 => format!("spark.sql('select * from {table}')"),
            3 => format!("spark.sql('''select id, t.*\n  from {table} as t''').drop('id')"),
            4 => format!("spark.read.format('delta').load('Tables/{table}')"),
            5 => {
                let v = self.var(r);
                self.line(format!("{v} = '{table}'"));
                format!("spark.table({v})")
            }
            6 => {
                let v = self.var(r);
                self.line(format!("def {v}():\n    return spark.table('{table}')"));
                format!("{v}()")
            }
            7 => format!("mylib.load(spark, '{table}')"),
            _ => format!("spark.read.parquet('Tables/{table}')"),
        };
        for _ in 0..r.below(4) {
            e = self.step(e, r);
        }
        e
    }

    /// The same rows, or some of them, reached another way.
    fn step(&mut self, e: String, r: &mut Rng) -> String {
        match r.below(35) {
            0 => format!("{e}.filter('id > 1')"),
            1 => format!("{e}.limit(5)"),
            2 => format!("{e}.withColumn('n', lit(1))"),
            3 => format!("{e}.select('*')"),
            4 => format!("{e}.cache()"),
            5 => format!("{e}.alias('o')"),
            6 => format!("{e}.transform(mylib.clean)"),
            7 => format!("mylib.clean({e})"),
            8 => {
                let v = self.var(r);
                self.line(format!("{v} = {e}"));
                v
            }
            9 => {
                let v = self.var(r);
                self.line(format!("{v} = None\nfor i in range(3):\n    {v} = {e}"));
                v
            }
            10 => {
                let v = self.var(r);
                self.line(format!(
                    "{v} = spark.table('cust')\nif flag:\n    {v} = {e}"
                ));
                v
            }
            11 => {
                let v = self.var(r);
                self.line(format!("{v} = {{'a': {e}}}"));
                format!("{v}['a']")
            }
            12 => {
                let v = self.var(r);
                self.line(format!("{v}, n = {e}, 1"));
                v
            }
            13 => {
                let v = self.var(r);
                self.line(format!(
                    "try:\n    {v} = {e}\nexcept Exception:\n    {v} = None"
                ));
                v
            }
            14 => {
                let v = self.var(r);
                self.line(format!("{e}.createOrReplaceTempView('{v}')"));
                format!("spark.sql('select * from {v}')")
            }
            15 => {
                let v = self.var(r);
                self.line(format!("def {v}(d):\n    return d.filter('id > 0')"));
                format!("{v}({e})")
            }
            16 => {
                let v = self.var(r);
                self.line(format!("{v} = lambda d: d.where('id > 0')"));
                format!("{e}.transform({v})")
            }
            17 => {
                let v = self.var(r);
                self.line(format!("{v} = [{e}]"));
                format!("{v}[0]")
            }
            18 => format!("{e}.repartition(4)"),
            19 => format!("{e}.union({e})"),
            20 => format!("{e}.join(spark.table('other'), 'id')"),
            21 => format!("spark.table('other').join({e}, 'id', 'right')"),
            22 => format!("{e}.withColumn('n', mylib.f(col('id')))"),
            23 => {
                let v = self.var(r);
                self.line(format!("with mylib.timer():\n    {v} = {e}"));
                v
            }
            24 => {
                let v = self.var(r);
                self.line(format!("{v} = [f for f in [{e}]]"));
                format!("{v}[0]")
            }
            25 => format!("({e} if flag else None)"),
            26 => {
                let v = self.var(r);
                self.line(format!(
                    "class C{v}:\n    def __init__(self):\n        self.df = {e}"
                ));
                format!("C{v}().df")
            }
            27 => format!("{e}.drop('amt')"),
            // Kept somewhere and taken out again.
            28..=33 => {
                let at = r.below(6);
                let v = self.var(r);
                let (keep, take) = [
                    ("V = {}\nV['a'] = E", "V['a']"),
                    ("V = mylib.box()\nV.df = E", "V.df"),
                    ("V = []\nV.append(E)", "V[0]"),
                    ("V = {}\nfor i in names():\n    V[i] = E", "V['a']"),
                    ("V = [None]\nV[0] = E", "V[0]"),
                    ("V = mylib.box()\nV.all['a'] = E", "V.all['a']"),
                ][at];
                self.line(keep.replace('V', &v).replace('E', &e));
                take.replace('V', &v)
            }
            _ => format!("({e})"),
        }
    }

    /// An expression that needs the column of `frame`.
    fn using(&mut self, frame: String, r: &mut Rng) -> String {
        let c = self.column(r);
        let f = frame;
        match r.below(52) {
            0 => format!("{f}.select({c}).collect()"),
            1 => format!("{f}.select('id', {c}).count()"),
            2 => format!("{f}.select(col({c})).show()"),
            3 => format!("{f}.select(['id', {c}]).show()"),
            4 => format!("{f}[{c}]"),
            5 => format!("{f}.Region"),
            6 => format!("{f}.filter({c} + ' = 1').count()"),
            7 => format!("{f}.filter(col({c}) == 1).count()"),
            8 => format!("{f}.filter(f\"{{{}}} > 1\").count()", {
                let v = self.var(r);
                self.line(format!("{v} = {c}"));
                v
            }),
            9 => format!("{f}.groupBy({c}).count()"),
            10 => format!("{f}.orderBy({c}).show()"),
            11 => format!("{f}.toPandas()[{c}].unique()"),
            12 => format!("{f}.toPandas().groupby({c}).size()"),
            13 => format!("{f}.agg({{{c}: 'max'}}).show()"),
            14 => format!("{f}.selectExpr('upper(Region) as u').show()"),
            15 => format!("[row[{c}] for row in {f}.collect()]"),
            16 => format!("[row.Region for row in {f}.collect()]"),
            17 => format!("{f}.dropDuplicates([{c}]).count()"),
            18 => format!("{f}.withColumnRenamed({c}, 'r').show()"),
            19 => format!("{f}.distinct().count()"),
            20 => format!("{f}.dropna().count()"),
            21 => format!("{f}.selectExpr('id', 'xxhash64(*) as h').count()"),
            22 => format!("{f}.select(countDistinct('*')).collect()"),
            23 => format!("getattr({f}, {c})"),
            24 => format!("{f}.join(spark.table('cust'), {c}).count()"),
            25 => format!("{f}.toPandas()[{c}].isin([1])"),
            26 => format!("{f}.first()[{c}]"),
            27 => format!("{f}.rdd.map(lambda t: t[{c}]).collect()"),
            28 => format!("{f}.toPandas().loc[:, {c}]"),
            29 => format!("{f}.show()"),
            30 => format!("mylib.save({f}, {c})"),
            31 => format!("{f}.write.partitionBy({c}).saveAsTable('t2')"),
            32 => format!("{f}.fillna(0, subset=[{c}]).select({c}).show()"),
            33 => format!("{f}.toPandas().sort_values(by={c})"),
            34 => format!("{f}.toPandas().to_csv('x.csv')"),
            35 => format!("{f}.toPandas().drop_duplicates()"),
            36 => format!("[{f}.select(c).count() for c in ['id', {c}]]"),
            37 => format!("spark.sql(f'select {{{}}} from orders').collect()", {
                let v = self.var(r);
                self.line(format!("{v} = {c}"));
                v
            }),
            38 => format!("spark.sql('select ' + {c} + ' from orders').collect()"),
            39 => format!("{f}.groupBy('id').pivot({c}).count().show()"),
            40 => format!("{f}.where({f}[{c}] == 1).count()"),
            41 => format!("{f}.select(expr('coalesce(Region, 1)')).show()"),
            42 => format!("{f}.select(when(col({c}) == 1, 2).otherwise(3)).show()"),
            43 => format!("{f}.select(sum(col({c})).over(Window.partitionBy('id'))).show()"),
            44 => format!("{f}.exceptAll({f}).count()"),
            45 => format!("DeltaTable.forName(spark, 'orders').delete({c} + ' = 1')"),
            46 => format!("DeltaTable.forName(spark, 'orders').update(set={{{c}: '1'}})"),
            47 => format!("mylib.run([{f}], {{'by': {c}}})"),
            _ => {
                let v = self.var(r);
                self.line(format!("{f}.createOrReplaceTempView('{v}')"));
                let sql = r.pick(&[
                    "select Region from V",
                    "select t.region from V t",
                    "select id from V where `Region` = 1",
                    "select id from V order by region",
                    "select count(distinct *) from V",
                    "with q as (select * from V) select max(q.Region) from q",
                    "select struct(*) from V",
                    "select xxhash64(*) from V",
                    "select distinct * from V",
                    "select id from V group by id having max(Region) > 1",
                    "select row_number() over (partition by Region order by id) n from V",
                    "select case when Region = 1 then 2 end x from V",
                ]);
                format!("spark.sql('{}').collect()", sql.replace('V', &v))
            }
        }
    }

    /// Follows the same name in another table, or says it in passing.
    fn aside(&mut self, r: &mut Rng) -> String {
        match r.below(8) {
            0 => "spark.table('cust').select('Region').count()".into(),
            1 => "spark.table('cust').toPandas()['Region']".into(),
            2 => "spark.table('cust').groupBy('Region').count()".into(),
            3 => "spark.sql('select Region from cust').collect()".into(),
            4 => "spark.table('cust').filter(\"Region = 1\").count()".into(),
            5 => "spark.table('cust').Region".into(),
            6 => "spark.table('orders').count()".into(),
            _ => "print('x')".into(),
        }
    }
}

/// The program and the same one without the use.
fn notebook(seed: u64) -> (String, String) {
    let r = &mut Rng::new(seed);
    let mut other = Code::default();
    let aside = other.aside(r);
    let mut code = Code {
        names: 50,
        ..Code::default()
    };
    let frame = code.frame("orders", r);
    let used = code.using(frame, r);
    let head = "import mylib\nimport pandas\nfrom delta.tables import DeltaTable\nfrom pyspark.sql import Window\nfrom pyspark.sql.functions import *\n# Region of each order\n";
    let (with, without) = match r.below(8) {
        0 => (format!("{aside}\n{used}"), aside),
        1 => (format!("{used}\n{aside}"), aside),
        2 if !used.contains('\n') => (format!("{aside}; {used}"), aside),
        3 => (format!("print({aside}, {used})"), format!("print({aside})")),
        4 => (
            format!("y = ({aside},\n     {used})"),
            format!("y = ({aside})"),
        ),
        5 => (
            format!("for i in range(2):\n    z = {aside}\n    y = {used}"),
            format!("for i in range(2):\n    z = {aside}"),
        ),
        6 => (
            format!("if flag:\n    z = {aside}\nelse:\n    y = {used}"),
            format!("if flag:\n    z = {aside}"),
        ),
        _ => (
            format!("def run():\n    z = {aside}\n    return {used}\n\nrun()"),
            format!("def run():\n    return {aside}\n\nrun()"),
        ),
    };
    let before = code.before.join("\n");
    (
        format!("{head}{before}\n{with}"),
        format!("{head}{without}"),
    )
}

/// How a program gets to another lakehouse, and whether that is certain.
fn go_to_l2(r: &mut Rng) -> (String, bool) {
    let certain = r.below(3) > 0;
    let line = if certain {
        r.pick(&[
            "spark.catalog.setCurrentDatabase('L2')",
            "spark.catalog.setCurrentDatabase('L2.dbo')",
            "spark.catalog.setCurrentCatalog('L2')",
            "db = 'L2'\nspark.catalog.setCurrentDatabase(db)",
            "spark.sql('USE L2')",
            "spark.sql('use database L2')",
            "spark.sql('SET CATALOG L2')",
            "spark.sql('USE L9')\nspark.sql('USE L2')",
            "def go(d):\n    spark.sql(f'USE {d}')\ngo('L2')",
            "for d in ['L9', 'LH', 'L2']:\n    spark.catalog.setCurrentDatabase(d)",
            "try:\n    spark.sql('USE L2')\nfinally:\n    pass",
        ])
    } else {
        r.pick(&[
            "spark.catalog.setCurrentDatabase(mylib.db())",
            "spark.sql(f'USE {mylib.db()}')",
            "q = 'USE ' + name\nspark.sql(q)",
            "if flag:\n    spark.sql('USE L2')",
            "while more():\n    spark.catalog.setCurrentDatabase('L2')",
            "s2 = spark.newSession()\ns2.sql('USE L2')",
            "class M:\n    def go(self):\n        spark.sql('USE L2')\nM().go()",
            "mylib.run(spark, 'USE L2')",
        ])
    };
    (line.into(), certain)
}

/// A program that reads `orders` after going to another lakehouse. A path
/// stays behind; a name goes along.
fn moved(seed: u64) -> Option<String> {
    let r = &mut Rng::new(seed);
    let (go, certain) = go_to_l2(r);
    let mut code = Code::default();
    let frame = code.frame("orders", r);
    let used = code.using(frame, r);
    let head = "import mylib\nimport pandas\nfrom delta.tables import DeltaTable\nfrom pyspark.sql import Window\nfrom pyspark.sql.functions import *\n";
    let text = format!("{head}{go}\n{}\n{used}", code.before.join("\n"));
    let g = lake()
        .lakehouse("L2")
        .table("L2.dbo.orders", "id Region amt")
        .table("L2.dbo.cust", "id Region")
        .table("L2.dbo.other", "id z")
        .notebook("Nb", "LH", &[&text])
        .build();
    let old = ask(&g, "LH.dbo.orders", "Region");
    let new = ask(&g, "L2.dbo.orders", "Region");
    let by_path = text.contains("Tables");
    // The table by its name as well: either of the two may be the use.
    let both = by_path && text.replace("Tables/", "Tables.").contains(" orders")
        || by_path && ["'orders'", "`orders`"].iter().any(|n| text.contains(n));
    let wrong = if both {
        (says(&old) + says(&new) == 0).then_some("nothing at all")
    } else if by_path {
        (says(&old) == 0).then_some("nothing where the path leads")
    } else if says(&new) == 0 {
        Some("nothing in L2")
    } else if certain && old.count(Effect::Breaks) + old.count(Effect::Changes) > 0 {
        Some("a certain answer in LH")
    } else if !certain && says(&old) == 0 {
        Some("nothing in LH")
    } else {
        None
    };
    wrong.map(|w| format!("{text}\n    says {w}"))
}

/// A query on a table nobody read, which can be `orders` under another name.
fn unread(seed: u64) -> Option<String> {
    let r = &mut Rng::new(seed);
    let q = Sql::query(r);
    // The whole row names no column, and only the documentation says so.
    if ["CHECKSUM(*)", "SELECT * FROM s"]
        .iter()
        .any(|w| q.ends_with(w) || q.contains("CHECKSUM("))
    {
        return None;
    }
    let (before, table) = [
        ("", "Old.dbo.sales"),
        ("", "WH.dbo.sales"),
        ("", "dbo.sales"),
        ("USE Old\nGO\n", "dbo.sales"),
        ("USE Old\nGO\n", "sales"),
    ][r.below(5)];
    let mut q = q;
    for name in ["WH.dbo.orders", "[dbo].[orders]", "dbo.orders", "orders"] {
        q = q.replace(name, table);
    }
    // Only this table can answer for the name.
    let q = q.replace("dbo.cust", "WH.dbo.cust");
    let sql = format!("{before}CREATE VIEW dbo.v AS {q}");
    let g = Lab::new()
        .warehouse("WH")
        .table("WH.dbo.orders", "id Region amt")
        .table("WH.dbo.cust", "id Region")
        .sql("WH", &[&sql])
        .build();
    let i = ask(&g, "WH.dbo.orders", "Region");
    let told = i.elsewhere.iter().any(|o| o.reason.id() == "unread_table") || says(&i) > 0;
    (!told).then_some(sql)
}

/// JSON a person wrote, with the column's name somewhere in it.
fn json(seed: u64) -> Option<String> {
    let r = &mut Rng::new(seed);
    let column = r.pick(&[
        "Region",
        "Name",
        "Status",
        "Value",
        "Type",
        "Source",
        "Description",
    ]);
    let mut text = match r.below(3) {
        0 => format!("{{\"{column}\": \"nm\"}}"),
        1 => format!("{{\"a\": \"{column}\"}}"),
        _ => format!("[{{\"x\": 1, \"{column}\": {{}}}}]"),
    };
    for _ in 0..r.below(4) {
        let key = r.pick(&["map", "name", "columns", "properties", "x", "type"]);
        text = match r.below(3) {
            0 => format!("{{\"{key}\": {text}}}"),
            1 => format!("[{text}, {{\"{key}\": 1}}]"),
            _ => format!("{{\n  \"{key}\": \"y\",\n  \"b\": {text}\n}}"),
        };
    }
    let lab = Lab::new()
        .lakehouse("LH")
        .table("LH.dbo.orders", &format!("id {column}"));
    let lab = match r.below(4) {
        0 => lab
            .item(ItemType::SparkJobDefinition, "Job")
            .def("Job", &[("Files/map.json", &text)]),
        1 => lab
            .notebook("Nb", "LH", &["x = 1"])
            .def("Nb", &[("builtin/map.json", &text)]),
        2 => lab
            .item(ItemType::from_api("Environment"), "Env")
            .def("Env", &[("Setting/map.json", &text)]),
        _ => {
            let under = r.pick(&["filter", "schemaMapping", "columnMappings", "body"]);
            text = format!(
                "{{\"properties\": {{\"activities\": [{{\"name\": \"x\", \"type\": \"WebHook\", \"typeProperties\": {{\"{under}\": {text}}}}}]}}}}"
            );
            lab.item(ItemType::DataPipeline, "Pipe")
                .def("Pipe", &[("pipeline-content.json", &text)])
        }
    };
    (says(&ask(&lab.build(), "LH.dbo.orders", column)) == 0).then(|| format!("{column}: {text}"))
}

/// A loop that changes what it reads from, one round at a time.
fn looped(seed: u64) -> (String, String) {
    let r = &mut Rng::new(seed);
    let mut code = Code::default();
    let hops = 1 + r.below(2);
    let mut lines = vec!["from pyspark.sql.functions import *".to_string()];
    for h in 0..hops {
        lines.push(format!("d{h} = spark.table('cust')"));
    }
    let head = r.pick(&[
        "while more():",
        "for i in range(9):",
        "for i in mylib.pages():",
    ]);
    lines.push(head.into());
    let used = code.using("d0".into(), r);
    lines.extend(
        code.before
            .iter()
            .flat_map(|l| l.lines())
            .map(|l| format!("    {l}")),
    );
    lines.push(format!("    y = {used}"));
    for h in 1..hops {
        lines.push(format!("    d{} = d{h}", h - 1));
    }
    let bare = lines.join("\n");
    let mut code = Code {
        names: 50,
        ..Code::default()
    };
    let last = code.frame("orders", r);
    let more = code.before.join("\n");
    let bare = format!("{more}\n{bare}");
    (
        format!("{bare}\n    d{} = {last}", hops - 1),
        "print(1)".into(),
    )
}

// ---- SQL -----------------------------------------------------------------

struct Sql;

impl Sql {
    fn column(r: &mut Rng) -> &'static str {
        r.pick(&["Region", "[Region]", "\"Region\"", "REGION", "region"])
    }

    /// Something that stands in `FROM` and is all of `orders`.
    fn source(r: &mut Rng, depth: usize) -> String {
        if depth == 0 {
            return r
                .pick(&["dbo.orders", "[dbo].[orders]", "orders", "WH.dbo.orders"])
                .into();
        }
        let inner = Self::source(r, depth - 1);
        match r.below(5) {
            0 => format!("(SELECT * FROM {inner}) q{depth}"),
            1 => format!("(SELECT TOP 5 * FROM {inner} WHERE id > 1) q{depth}"),
            2 => format!("(SELECT s.* FROM {inner} s) AS q{depth}").replace(
                &format!("{inner} s"),
                &if inner.starts_with('(') {
                    inner.replace(&format!("q{}", depth - 1), "s")
                } else {
                    format!("{inner} s")
                },
            ),
            3 => format!("(SELECT *, 1 AS n{depth} FROM {inner}) q{depth}"),
            _ => inner,
        }
    }

    fn query(r: &mut Rng) -> String {
        let depth = r.below(3);
        let from = Self::source(r, depth);
        let c = Self::column(r);
        // The source under a name of our own.
        let with = format!("WITH s AS (SELECT * FROM {from}) ");
        let body = match r.below(20) {
            0 => format!("SELECT s.{c} FROM s"),
            1 => format!("SELECT s.id FROM s WHERE s.{c} = 1"),
            2 => format!("SELECT MAX({c}) m FROM s"),
            3 => format!("SELECT id FROM s ORDER BY {c}"),
            4 => format!("SELECT COUNT(*) n FROM s GROUP BY {c}"),
            5 => format!("SELECT s.id FROM s JOIN dbo.cust c ON c.Region = s.{c}"),
            6 => format!("SELECT CASE WHEN {c} = 1 THEN 2 END x FROM s"),
            7 => format!("SELECT ROW_NUMBER() OVER (PARTITION BY {c} ORDER BY id) n FROM s"),
            8 => "SELECT CHECKSUM(*) h FROM s".into(),
            9 => "SELECT id, BINARY_CHECKSUM(*) h FROM s".into(),
            10 => "SELECT * FROM s".into(),
            11 => format!(
                "SELECT id FROM s WHERE EXISTS (SELECT 1 FROM dbo.cust c WHERE c.Region = s.{c})"
            ),
            12 => format!("SELECT c.Region FROM dbo.cust c WHERE c.Region IN (SELECT {c} FROM s)"),
            13 => format!("SELECT Region FROM dbo.cust UNION SELECT {c} FROM s"),
            14 => format!("SELECT Region FROM dbo.cust EXCEPT SELECT {c} FROM s"),
            15 => format!("SELECT x.r FROM s CROSS APPLY (SELECT s.{c} AS r) x"),
            16 => format!("SELECT CONCAT({c}, '-', id) k FROM s"),
            17 => format!("SELECT (SELECT TOP 1 {c} FROM s) one"),
            18 => format!(
                "SELECT COALESCE(c.Region, s.{c}) r FROM dbo.cust c LEFT JOIN s ON s.id = c.id"
            ),
            _ => format!("SELECT SUM(amt) OVER (ORDER BY {c}) t FROM s"),
        };
        format!("{with}{body}")
    }
}

fn warehouse(seed: u64) -> String {
    let r = &mut Rng::new(seed);
    let q = Sql::query(r);
    match r.below(12) {
        0..=3 => format!("CREATE VIEW dbo.v AS {q}"),
        4 => format!("CREATE OR ALTER PROCEDURE dbo.p AS\nBEGIN\n  {q};\nEND"),
        5 => format!("CREATE PROCEDURE dbo.p @x int AS\nIF @x = 1\nBEGIN\n  {q}\nEND"),
        6 => format!(
            "CREATE PROCEDURE dbo.p AS\nEXEC sp_executesql N'{}'",
            q.replace('\'', "''")
        ),
        7 => {
            let c = Sql::column(r);
            format!(
                "CREATE PROCEDURE dbo.p AS\nSELECT * INTO #t FROM dbo.orders;\nSELECT {c} FROM #t"
            )
        }
        8 => {
            let c = Sql::column(r);
            r.pick(&[
                "CREATE PROCEDURE dbo.p AS UPDATE dbo.orders SET COL = 1 WHERE id = 1",
                "CREATE PROCEDURE dbo.p AS UPDATE o SET o.COL = c.Region FROM dbo.orders o JOIN dbo.cust c ON c.id = o.id",
                "CREATE PROCEDURE dbo.p AS UPDATE c SET c.Region = o.COL FROM dbo.cust c JOIN dbo.orders o ON c.id = o.id",
                "CREATE PROCEDURE dbo.p AS DELETE FROM dbo.orders WHERE COL = 1",
                "CREATE PROCEDURE dbo.p AS INSERT INTO dbo.orders (id, COL) SELECT id, Region FROM dbo.cust",
                "CREATE PROCEDURE dbo.p AS INSERT INTO dbo.cust (id, Region) SELECT id, COL FROM dbo.orders",
                "CREATE PROCEDURE dbo.p AS MERGE dbo.cust AS t USING dbo.orders AS s ON t.id = s.id WHEN MATCHED THEN UPDATE SET t.Region = s.COL;",
            ])
            .replace("COL", c)
        }
        9 => format!(
            "CREATE VIEW dbo.a AS SELECT * FROM dbo.orders\nGO\nCREATE VIEW dbo.b AS SELECT {} FROM dbo.a",
            Sql::column(r)
        ),
        10 => format!("CREATE FUNCTION dbo.f() RETURNS TABLE AS RETURN ({})", {
            let c = Sql::column(r);
            format!("SELECT {c} FROM dbo.orders")
        }),
        _ => format!("-- Region\n{q}"),
    }
}

// ---- models --------------------------------------------------------------

/// The files of a semantic model.
type Files = Vec<(String, String)>;

/// A model over `orders` and a report on it, with one use of the column.
fn model(seed: u64) -> (Files, Files) {
    let r = &mut Rng::new(seed);
    let col = r.pick(&["Region", "Area"]);
    let named = "\tcolumn COL\n\t\tsourceColumn: Region\n".replace("COL", col);
    let mut orders = String::from("table Orders\n\tcolumn id\n\t\tsourceColumn: id\n\n");
    let mut report = Vec::new();
    let mut used = true;
    match r.below(6) {
        0 => orders.push_str(&named),
        1 => {
            let dax = r.pick(&[
                "DISTINCTCOUNT(Orders[COL])",
                "CALCULATE(COUNTROWS(Orders), Orders[COL] = \"x\")",
                "CALCULATE(COUNTROWS(Orders), 'Orders'[COL] IN {\"a\", \"b\"})",
                "VAR a = VALUES(Orders[COL]) RETURN COUNTROWS(a)",
                "MAXX(Orders, [COL])",
                "COUNTROWS(FILTER(Orders, ISBLANK(Orders[COL])))",
                "CONCATENATEX(VALUES(Orders[COL]), Orders[COL], \",\")",
            ]);
            orders.push_str(&format!(
                "\tmeasure M = {}\n\n{named}",
                dax.replace("COL", col)
            ));
        }
        2 => {
            orders.push_str(&named);
            orders.push_str(&format!("\n\tcolumn Calc = UPPER(Orders[{col}])\n"));
        }
        3 => {
            orders.push_str(&named);
            let visual = r"{'name': 'v', 'visual': {'visualType': 'card', 'query': {'queryState': {'Values': {'projections': [{'field': {'Column': {'Expression': {'SourceRef': {'Entity': 'Orders'}}, 'Property': 'COL'}}, 'queryRef': 'Orders.COL'}]}}}}}";
            report.push((
                "definition/pages/p/visuals/v/visual.json".to_string(),
                visual.replace('\'', "\"").replace("COL", col),
            ));
        }
        4 => {
            orders.push_str(&named);
            orders.push_str(&format!("\t\tsortByColumn: {col}\n"));
        }
        _ => used = false,
    }
    let steps = r.pick(&[
        "",
        ",\n\t\t\t\t    A = Table.SelectRows(T, each [Region] <> null)",
        ",\n\t\t\t\t    A = Table.RenameColumns(T, {{\"Region\", \"Region\"}})",
        ",\n\t\t\t\t    A = Table.SelectColumns(T, {\"id\", \"Region\"})",
        ",\n\t\t\t\t    A = Table.Distinct(T)",
        ",\n\t\t\t\t    A = Table.TransformColumns(T, {{\"Region\", Text.Upper}})",
        ",\n\t\t\t\t    A = Table.Group(T, {\"Region\"}, {{\"n\", each Table.RowCount(_)}})",
    ]);
    if used && r.one_in(2) {
        orders.push_str("\n\tpartition Orders = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: orders\n\t\t\tschemaName: dbo\n\t\t\texpressionSource: Db\n");
    } else {
        let steps = if used || !steps.is_empty() {
            steps
        } else {
            ",\n\t\t\t\t    A = Table.Distinct(T)"
        };
        let last = if steps.is_empty() { "T" } else { "A" };
        orders.push_str(&format!("\n\tpartition Orders = m\n\t\tmode: import\n\t\tsource =\n\t\t\t\tlet\n\t\t\t\t    S = Sql.Database(\"x.datawarehouse.fabric.microsoft.com\", \"{}\"),\n\t\t\t\t    T = S{{[Schema=\"dbo\",Item=\"orders\"]}}[Data]{steps}\n\t\t\t\tin\n\t\t\t\t    {last}\n", id("LH")));
    }
    let expression = format!(
        "expression Db = Sql.Database(\"x.datawarehouse.fabric.microsoft.com\", \"{}\")\n",
        id("LH")
    );
    (
        vec![
            ("definition/tables/Orders.tmdl".into(), orders),
            ("definition/expressions.tmdl".into(), expression),
        ],
        report,
    )
}

fn model_graph(seed: u64) -> (String, ColumnGraph) {
    let (model, report) = model(seed);
    let borrowed = |p: &[(String, String)]| -> Vec<(String, String)> { p.to_vec() };
    let parts = borrowed(&model);
    let parts: Vec<(&str, &str)> = parts.iter().map(|(a, b)| (&**a, &**b)).collect();
    let mut lab = lake()
        .item(ItemType::SemanticModel, "Sales")
        .def("Sales", &parts);
    if !report.is_empty() {
        let mut parts: Vec<(&str, &str)> = report.iter().map(|(a, b)| (&**a, &**b)).collect();
        let to = format!(
            "{{\"datasetReference\": {{\"byConnection\": {{\"pbiModelDatabaseName\": \"{}\"}}}}}}",
            id("Sales")
        );
        parts.push(("definition.pbir", &to));
        lab = lab.item(ItemType::Report, "Rep").def("Rep", &parts);
        return (format!("{model:?}\n{report:?}"), lab.build());
    }
    (model[0].1.clone(), lab.build())
}

// ---- the runs ------------------------------------------------------------

/// What is wrong with the program of a seed, if anything.
fn silent(kind: &str, seed: u64) -> Option<String> {
    let nb = |code: &str| {
        let g = lake().notebook("Nb", "LH", &[code]).build();
        ask(&g, "LH.dbo.orders", "Region")
    };
    match kind {
        "moved" => moved(seed),
        "unread" => unread(seed),
        "json" => json(seed),
        "notebook" | "loop" => {
            let (with, without) = if kind == "loop" {
                looped(seed)
            } else {
                notebook(seed)
            };
            let (a, b) = (says(&nb(&with)), says(&nb(&without)));
            (a <= b).then(|| format!("{with}\n    says {a}, and {b} without the use"))
        }
        "sql" => {
            let sql = warehouse(seed);
            let g = Lab::new()
                .warehouse("WH")
                .table("WH.dbo.orders", "id Region amt")
                .table("WH.dbo.cust", "id Region")
                .sql("WH", &[&sql])
                .build();
            (says(&ask(&g, "dbo.orders", "Region")) == 0).then_some(sql)
        }
        _ => {
            let (text, g) = model_graph(seed);
            (says(&ask(&g, "LH.dbo.orders", "Region")) == 0).then_some(text)
        }
    }
}

const KINDS: [&str; 7] = [
    "notebook", "loop", "sql", "model", "moved", "unread", "json",
];

fn run(seeds: std::ops::Range<u64>, show: usize) {
    let mut bad = Vec::new();
    let mut lines = Vec::new();
    for kind in KINDS {
        let mut n = 0;
        for seed in seeds.clone() {
            if let Some(what) = silent(kind, seed) {
                n += 1;
                if n <= show {
                    bad.push(format!("---- {kind} {seed}\n{what}"));
                }
            }
        }
        lines.push(format!("{kind}: {n} of {}", seeds.end - seeds.start));
    }
    println!("{}", lines.join(", "));
    assert!(bad.is_empty(), "{}\n{}", lines.join(", "), bad.join("\n"));
}

#[test]
fn a_use_in_a_random_program_is_never_silent() {
    run(0..1_500, 5);
}

/// The long run: `cargo test -p sqlly-fabric --release -- --ignored random`.
/// `FABRIC_SEEDS` sets how many seeds of each kind.
#[test]
#[ignore = "takes minutes"]
fn a_use_in_many_random_programs_is_never_silent() {
    let n = std::env::var("FABRIC_SEEDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200_000);
    run(0..n, 12);
}
