//! pgvector columns and indexes, and the searches over them.
//!
//! pgvector may live in any schema, so operators are written with theirs:
//! `OPERATOR("ext".<=>)`. It is the same operator, so indexes still apply.

use super::{ExtVersion, cell, flag, ident, literal, names};
use crate::tool_read::ToolTable;

/// Kinds of column pgvector can index. `Bit` is PostgreSQL's own type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorKind {
    Vector,
    Halfvec,
    Sparsevec,
    Bit,
}

impl VectorKind {
    /// From a type name with or without schema and length.
    pub fn parse(sql_type: &str) -> Option<Self> {
        let name = sql_type.split('(').next()?;
        let name = name.rsplit('.').next()?.trim().trim_matches('"');
        match name {
            "vector" => Some(Self::Vector),
            "halfvec" => Some(Self::Halfvec),
            "sparsevec" => Some(Self::Sparsevec),
            "bit" | "bit varying" => Some(Self::Bit),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Vector => "vector",
            Self::Halfvec => "halfvec",
            Self::Sparsevec => "sparsevec",
            Self::Bit => "bit",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    Cosine,
    L2,
    InnerProduct,
    L1,
    Hamming,
    Jaccard,
}

impl Metric {
    pub fn operator(self) -> &'static str {
        match self {
            Self::Cosine => "<=>",
            Self::L2 => "<->",
            Self::InnerProduct => "<#>",
            Self::L1 => "<+>",
            Self::Hamming => "<~>",
            Self::Jaccard => "<%>",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Cosine => "cosine",
            Self::L2 => "l2",
            Self::InnerProduct => "ip",
            Self::L1 => "l1",
            Self::Hamming => "hamming",
            Self::Jaccard => "jaccard",
        }
    }

    pub fn opclass(self, kind: VectorKind) -> String {
        format!("{}_{}_ops", kind.name(), self.suffix())
    }

    pub fn from_opclass(opclass: &str) -> Option<Self> {
        let name = opclass.strip_suffix("_ops")?;
        match name.rsplit('_').next()? {
            "cosine" => Some(Self::Cosine),
            "l2" => Some(Self::L2),
            "ip" => Some(Self::InnerProduct),
            "l1" => Some(Self::L1),
            "hamming" => Some(Self::Hamming),
            "jaccard" => Some(Self::Jaccard),
            _ => None,
        }
    }

    /// What this pgvector can compute for `kind`. L1 got its operator in 0.7.
    pub fn choices(kind: VectorKind, version: ExtVersion) -> Vec<Self> {
        if kind == VectorKind::Bit {
            return vec![Self::Hamming, Self::Jaccard];
        }
        let mut all = vec![Self::Cosine, Self::L2, Self::InnerProduct];
        if version >= ExtVersion(0, 7) {
            all.push(Self::L1);
        }
        all
    }
}

/// How one row is named, so that it can be found again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKey {
    Primary(Vec<String>),
    /// No primary key: partition and position. An UPDATE moves the row.
    Location,
}

impl RowKey {
    fn from_columns(columns: Vec<String>) -> Self {
        if columns.is_empty() {
            Self::Location
        } else {
            Self::Primary(columns)
        }
    }

    pub fn width(&self) -> usize {
        match self {
            Self::Primary(columns) => columns.len(),
            Self::Location => 2,
        }
    }

    /// The columns of the key, as the table calls them.
    pub fn names(&self) -> Vec<String> {
        match self {
            Self::Primary(columns) => columns.clone(),
            Self::Location => vec!["tableoid".to_string(), "ctid".to_string()],
        }
    }

    /// The SQL of each part of the key, and what [`Self::read`] calls it.
    pub(super) fn parts(&self) -> Vec<(String, String)> {
        let names = self.names().into_iter().enumerate();
        names
            .map(|(i, name)| (ident(&name), format!("k{i}")))
            .collect()
    }

    /// `"id"::text AS k0, …`
    pub(super) fn select_list(&self) -> String {
        self.parts()
            .iter()
            .map(|(expr, alias)| format!("{expr}::text AS {alias}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn aliases(&self, prefix: &str) -> String {
        (0..self.width())
            .map(|i| format!("{prefix}k{i}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The literals take the type of their column, so its index is used.
    fn condition(&self, key: &[String]) -> Option<String> {
        if key.len() != self.width() {
            return None;
        }
        Some(match self {
            Self::Primary(columns) => columns
                .iter()
                .zip(key)
                .map(|(column, value)| format!("{} = {}", ident(column), literal(value)))
                .collect::<Vec<_>>()
                .join(" AND "),
            Self::Location => format!(
                "tableoid = {}::oid AND ctid = {}::tid",
                literal(&key[0]),
                literal(&key[1])
            ),
        })
    }

    /// The key of `row`, `None` when a part is missing.
    pub fn read(&self, table: &ToolTable, row: usize) -> Option<Vec<String>> {
        (0..self.width())
            .map(|i| cell(table, row, &format!("k{i}")))
            .collect()
    }
}

/// What a search compares: a column, or the expression of an index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorTarget {
    pub schema: String,
    pub table: String,
    /// SQL of the left operand, over the table's own columns.
    pub expr: String,
    /// The type with its length, as SQL.
    pub sql_type: String,
    pub kind: VectorKind,
    /// The schema of the distance operators.
    pub ext_schema: String,
    pub key: RowKey,
    /// The condition of a partial index.
    pub predicate: Option<String>,
}

impl VectorTarget {
    pub fn table_sql(&self) -> String {
        format!("{}.{}", ident(&self.schema), ident(&self.table))
    }

    fn operator(&self, metric: Metric) -> String {
        format!(
            "OPERATOR({}.{})",
            ident(&self.ext_schema),
            metric.operator()
        )
    }

    fn distance(&self, metric: Metric, query: &str) -> String {
        format!("{} {} {query}", self.expr, self.operator(metric))
    }

    fn conditions(&self, more: &[String]) -> String {
        let all: Vec<String> = self
            .predicate
            .iter()
            .map(|p| format!("({p})"))
            .chain(more.iter().cloned())
            .collect();
        if all.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", all.join(" AND "))
        }
    }

    fn not_null(&self) -> String {
        format!("{} IS NOT NULL", self.expr)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryVector {
    /// Checked by [`parse_vector`].
    Literal(String),
    Row(Vec<String>),
}

impl QueryVector {
    pub(super) fn sql(&self, target: &VectorTarget) -> Option<String> {
        Some(match self {
            Self::Literal(text) => format!("{}::{}", literal(text), target.sql_type),
            Self::Row(key) => format!(
                "(SELECT {} FROM {} WHERE {} LIMIT 1)",
                target.expr,
                target.table_sql(),
                target.key.condition(key)?
            ),
        })
    }
}

/// Whether the statement may take an approximate index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accuracy {
    AsPlanned,
    /// Reads every row: adding zero is an expression no index is ordered by.
    Exact,
}

fn order_by(distance: &str, accuracy: Accuracy) -> String {
    match accuracy {
        Accuracy::AsPlanned => distance.to_string(),
        Accuracy::Exact => format!("({distance})::float8 + 0::float8"),
    }
}

fn label_sql(label: Option<&str>) -> String {
    label
        .map(|column| format!(", {}::text AS label", ident(column)))
        .unwrap_or_default()
}

/// The `limit` nearest rows, nearest first. `None` when a row key does not
/// fit the table.
pub fn search_sql(
    target: &VectorTarget,
    metric: Metric,
    query: &QueryVector,
    label: Option<&str>,
    limit: usize,
    accuracy: Accuracy,
) -> Option<String> {
    let distance = target.distance(metric, &query.sql(target)?);
    let more = match accuracy {
        Accuracy::Exact => vec![target.not_null()],
        Accuracy::AsPlanned => Vec::new(),
    };
    Some(format!(
        "SELECT {}{}, ({distance})::float8 AS distance\nFROM {}{}\nORDER BY {}\nLIMIT {limit}",
        target.key.select_list(),
        label_sql(label),
        target.table_sql(),
        target.conditions(&more),
        order_by(&distance, accuracy),
    ))
}

/// The text half of a hybrid search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextQuery {
    pub column: String,
    pub is_tsvector: bool,
    /// A text search configuration, such as `english`.
    pub config: String,
    pub words: String,
}

/// Rows each half hands to the fusion.
pub const FUSION_POOL: usize = 100;
/// No distance at all (the row searched from is gone or has no vector) and NaN
/// (a zero vector), which PostgreSQL sorts above infinity, are not near.
const NEAR: &str = "distance < 'Infinity'::float8";
/// The constant of reciprocal rank fusion.
pub const FUSION_K: usize = 60;

/// Vector and full-text ranks joined by reciprocal rank fusion.
/// `websearch_to_tsquery` came with PostgreSQL 11.
pub fn hybrid_sql(
    target: &VectorTarget,
    metric: Metric,
    query: &QueryVector,
    text: &TextQuery,
    label: Option<&str>,
    limit: usize,
    server_version: u32,
) -> Option<String> {
    let distance = target.distance(metric, &query.sql(target)?);
    let config = format!("{}::regconfig", literal(&text.config));
    let parse = if server_version >= 110_000 {
        "websearch_to_tsquery"
    } else {
        "plainto_tsquery"
    };
    let words = format!("{parse}({config}, {})", literal(&text.words));
    let document = if text.is_tsvector {
        ident(&text.column)
    } else {
        format!("to_tsvector({config}, {})", ident(&text.column))
    };
    let keys = target.key.select_list();
    let labels = label_sql(label);
    let label_out = label.map(|_| ", label").unwrap_or_default();
    let label_pick = label
        .map(|_| ", COALESCE(s.label, w.label) AS label")
        .unwrap_or_default();
    let plain = target.key.aliases("");
    let picked = (0..target.key.width())
        .map(|i| format!("COALESCE(s.k{i}, w.k{i}) AS k{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let joined = (0..target.key.width())
        .map(|i| format!("s.k{i} = w.k{i}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let from = target.table_sql();
    let by_text = target.conditions(&[format!("{document} @@ {words}")]);
    Some(format!(
        "WITH by_vector AS (\n  SELECT {plain}{label_out}, row_number() OVER (ORDER BY distance) AS place\n  \
         FROM (SELECT {keys}{labels}, ({distance})::float8 AS distance FROM {from}{}\n    \
         ORDER BY {distance} LIMIT {FUSION_POOL}) nearest\n  WHERE {NEAR}\n), by_words AS (\n  \
         SELECT {plain}{label_out}, row_number() OVER (ORDER BY relevance DESC) AS place\n  \
         FROM (SELECT {keys}{labels}, ts_rank_cd({document}, {words}) AS relevance FROM {from}{by_text}\n    \
         ORDER BY relevance DESC LIMIT {FUSION_POOL}) matching\n)\n\
         SELECT {picked}{label_pick}, s.place::int8 AS vector_rank, w.place::int8 AS text_rank,\n  \
         (COALESCE(1.0 / ({FUSION_K} + s.place), 0) + COALESCE(1.0 / ({FUSION_K} + w.place), 0))::float8 AS score\n\
         FROM by_vector s FULL JOIN by_words w ON {joined}\nORDER BY score DESC, {plain}\nLIMIT {limit}",
        target.conditions(&[]),
    ))
}

/// `search`, from [`search_sql`] or [`hybrid_sql`], for the user to run: the
/// key and the label have the names of their columns, since the masking rules
/// go by the names of a result.
pub fn script_sql(search: &str, key: &RowKey, label: Option<&str>, hybrid: bool) -> String {
    let mut columns: Vec<String> = key
        .names()
        .iter()
        .enumerate()
        .map(|(i, name)| format!("found.k{i} AS {}", ident(name)))
        .collect();
    columns.extend(label.map(|name| format!("found.label AS {}", ident(name))));
    let (figures, near, order) = if hybrid {
        (
            "found.vector_rank, found.text_rank, found.score",
            String::new(),
            format!("found.score DESC, {}", key.aliases("found.")),
        )
    } else {
        (
            "found.distance",
            format!("\nWHERE found.{NEAR}"),
            "found.distance".to_string(),
        )
    };
    format!(
        "SELECT {}, {figures}\nFROM (\n{search}\n) AS found{near}\nORDER BY {order};\n",
        columns.join(", ")
    )
}

/// Every column of a pgvector type, with what a search needs to know. The key
/// comes from the constraint: the index of a primary key also lists the
/// columns it only includes, and those can be null.
/// Owned types are found through the extension, so a type of the same name
/// from somewhere else is left out.
pub const COLUMNS_SQL: &str = "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name, \
a.attname::text AS column_name, format_type(a.atttypid, a.atttypmod) AS sql_type, \
a.atttypmod::text AS dims, c.relkind::text AS kind, c.reltuples::int8::text AS est_rows, \
pg_table_size(c.oid)::text AS bytes, xn.nspname::text AS ext_schema, x.extversion AS ext_version, \
(SELECT json_agg(ka.attname::text ORDER BY k.ord)::text FROM pg_catalog.pg_constraint p \
CROSS JOIN LATERAL unnest(p.conkey) WITH ORDINALITY k(num, ord) \
JOIN pg_catalog.pg_attribute ka ON ka.attrelid = p.conrelid AND ka.attnum = k.num \
WHERE p.conrelid = c.oid AND p.contype = 'p') AS key_columns, \
(SELECT json_agg(json_build_array(o.attname::text, ot.typname::text) ORDER BY o.attnum)::text \
FROM pg_catalog.pg_attribute o JOIN pg_catalog.pg_type ot ON ot.oid = o.atttypid \
WHERE o.attrelid = c.oid AND o.attnum > 0 AND NOT o.attisdropped) AS all_columns \
FROM pg_catalog.pg_extension x \
JOIN pg_catalog.pg_namespace xn ON xn.oid = x.extnamespace \
JOIN pg_catalog.pg_depend d ON d.refclassid = 'pg_catalog.pg_extension'::regclass \
AND d.refobjid = x.oid AND d.deptype = 'e' AND d.classid = 'pg_catalog.pg_type'::regclass \
JOIN pg_catalog.pg_type t ON t.oid = d.objid AND t.typname IN ('vector', 'halfvec', 'sparsevec') \
JOIN pg_catalog.pg_attribute a ON a.atttypid = t.oid AND a.attnum > 0 AND NOT a.attisdropped \
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid AND c.relkind IN ('r', 'p', 'm') \
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
WHERE x.extname = 'vector' AND n.nspname !~ '^pg_' ORDER BY 1, 2, a.attnum";

/// HNSW and IVFFlat indexes. The key comes from the index's own attribute,
/// so an index on an expression is as usable as one on a column. The index
/// of a partitioned table holds nothing itself, so its size is unknown.
pub const INDEXES_SQL: &str = "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name, \
xn.nspname::text AS index_schema, ic.relname::text AS index_name, am.amname::text AS method, \
opc.opcname::text AS opclass, opn.nspname::text AS ext_schema, \
pg_get_indexdef(i.indexrelid, 1, true) AS expr, format_type(ia.atttypid, ia.atttypmod) AS sql_type, \
pg_get_expr(i.indpred, i.indrelid) AS predicate, array_to_json(ic.reloptions)::text AS options, \
i.indisvalid::text AS is_valid, NULLIF(pg_relation_size(ic.oid), 0)::text AS index_bytes, \
c.reltuples::int8::text AS est_rows, pg_table_size(c.oid)::text AS bytes, \
c.relkind::text AS kind, st.idx_scan::text AS scans, \
(SELECT json_agg(ka.attname::text ORDER BY k.ord)::text FROM pg_catalog.pg_constraint p \
CROSS JOIN LATERAL unnest(p.conkey) WITH ORDINALITY k(num, ord) \
JOIN pg_catalog.pg_attribute ka ON ka.attrelid = p.conrelid AND ka.attnum = k.num \
WHERE p.conrelid = c.oid AND p.contype = 'p') AS key_columns, \
current_setting('hnsw.ef_search', true) AS ef_search, \
current_setting('ivfflat.probes', true) AS probes \
FROM pg_catalog.pg_index i \
JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid \
JOIN pg_catalog.pg_namespace xn ON xn.oid = ic.relnamespace \
JOIN pg_catalog.pg_am am ON am.oid = ic.relam AND am.amname IN ('hnsw', 'ivfflat') \
JOIN pg_catalog.pg_class c ON c.oid = i.indrelid \
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
JOIN pg_catalog.pg_attribute ia ON ia.attrelid = ic.oid AND ia.attnum = 1 \
JOIN pg_catalog.pg_opclass opc ON opc.oid = i.indclass[0] \
JOIN pg_catalog.pg_namespace opn ON opn.oid = opc.opcnamespace \
LEFT JOIN pg_catalog.pg_stat_user_indexes st ON st.indexrelid = i.indexrelid \
ORDER BY 1, 2, 4";

/// How much a table holds, as far as the server knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableSize {
    /// The planner's estimate; `None` before the first ANALYZE.
    pub rows: Option<u64>,
    /// With TOAST, where long vectors are. `None` for a partitioned table.
    pub bytes: Option<u64>,
}

/// Scans below both of these run without asking.
const FREE_ROWS: u64 = 1_000_000;
const FREE_BYTES: u64 = 1 << 30;

impl TableSize {
    fn read(table: &ToolTable, row: usize) -> Self {
        let number = |name| cell(table, row, name).and_then(|text| text.parse::<u64>().ok());
        let partitioned = cell(table, row, "kind").as_deref() == Some("p");
        let bytes = number("bytes").filter(|_| !partitioned);
        Self {
            // Never analyzed: -1, which is no u64, or 0 before PostgreSQL 14.
            rows: number("est_rows").filter(|rows| *rows > 0 || bytes == Some(0)),
            bytes,
        }
    }

    /// Whether reading the whole table `passes` times needs a yes first. An
    /// unknown size in bytes does; without a row estimate the bytes decide.
    pub fn is_expensive(self, passes: u64) -> bool {
        let over = |size: u64, free: u64| size.saturating_mul(passes.max(1)) > free;
        self.rows.is_some_and(|rows| over(rows, FREE_ROWS))
            || self.bytes.is_none_or(|bytes| over(bytes, FREE_BYTES))
    }

    /// Whether [`super::tuning::sample_sql`] takes pages instead of reading
    /// the whole table.
    pub fn sampled_by_page(self) -> bool {
        self.rows.is_some_and(|rows| rows > 100_000)
    }

    /// Whether taking a sample needs a yes first.
    pub fn sample_is_expensive(self) -> bool {
        !self.sampled_by_page() && self.is_expensive(1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorColumn {
    pub target: VectorTarget,
    pub column: String,
    /// `None` when the column takes vectors of any length.
    pub dimensions: Option<u32>,
    pub size: TableSize,
    pub partitioned: bool,
    pub version: ExtVersion,
    /// The table's other columns and their types.
    pub others: Vec<(String, String)>,
}

impl VectorColumn {
    pub fn title(&self) -> String {
        format!(
            "{}.{}.{}",
            self.target.schema, self.target.table, self.column
        )
    }

    /// Columns full-text search reads, and whether each is a tsvector.
    pub fn text_columns(&self) -> Vec<(String, bool)> {
        self.others
            .iter()
            .filter_map(|(name, kind)| match kind.as_str() {
                "tsvector" => Some((name.clone(), true)),
                "text" | "varchar" | "bpchar" => Some((name.clone(), false)),
                _ => None,
            })
            .collect()
    }
}

pub fn read_columns(table: &ToolTable) -> Vec<VectorColumn> {
    (0..table.rows.len())
        .filter_map(|row| {
            let column = cell(table, row, "column_name")?;
            let sql_type = cell(table, row, "sql_type")?;
            let others = cell(table, row, "all_columns")
                .and_then(|text| serde_json::from_str::<Vec<(String, String)>>(&text).ok())
                .unwrap_or_default();
            Some(VectorColumn {
                target: VectorTarget {
                    schema: cell(table, row, "schema_name")?,
                    table: cell(table, row, "table_name")?,
                    expr: ident(&column),
                    kind: VectorKind::parse(&sql_type)?,
                    sql_type,
                    ext_schema: cell(table, row, "ext_schema")?,
                    key: RowKey::from_columns(names(cell(table, row, "key_columns"))),
                    predicate: None,
                },
                dimensions: cell(table, row, "dims").and_then(|text| text.parse().ok()),
                size: TableSize::read(table, row),
                partitioned: cell(table, row, "kind").as_deref() == Some("p"),
                version: ExtVersion::parse(&cell(table, row, "ext_version")?)?,
                others: others
                    .into_iter()
                    .filter(|(name, _)| *name != column)
                    .collect(),
                column,
            })
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexMethod {
    Hnsw,
    Ivfflat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorIndex {
    pub target: VectorTarget,
    pub schema: String,
    pub name: String,
    pub method: IndexMethod,
    pub metric: Metric,
    /// `m=16`, as stored; empty when all are the defaults.
    pub options: Vec<String>,
    /// `false` after a build that failed or is still running.
    pub valid: bool,
    pub bytes: Option<u64>,
    pub size: TableSize,
    pub partitioned: bool,
    /// Since the statistics were last reset.
    pub scans: Option<u64>,
    /// The search setting of this session, as the server has it.
    pub current: Option<i64>,
}

impl VectorIndex {
    pub fn option(&self, name: &str) -> Option<u32> {
        self.options.iter().find_map(|entry| {
            let (key, value) = entry.split_once('=')?;
            (key == name).then(|| value.parse().ok())?
        })
    }

    /// 100 unless set.
    pub fn lists(&self) -> u32 {
        self.option("lists").unwrap_or(100)
    }
}

pub fn read_indexes(table: &ToolTable) -> Vec<VectorIndex> {
    (0..table.rows.len())
        .filter_map(|row| {
            let method = match cell(table, row, "method")?.as_str() {
                "hnsw" => IndexMethod::Hnsw,
                "ivfflat" => IndexMethod::Ivfflat,
                _ => return None,
            };
            let setting = match method {
                IndexMethod::Hnsw => "ef_search",
                IndexMethod::Ivfflat => "probes",
            };
            let sql_type = cell(table, row, "sql_type")?;
            Some(VectorIndex {
                target: VectorTarget {
                    schema: cell(table, row, "schema_name")?,
                    table: cell(table, row, "table_name")?,
                    expr: cell(table, row, "expr")?,
                    kind: VectorKind::parse(&sql_type)?,
                    sql_type,
                    ext_schema: cell(table, row, "ext_schema")?,
                    key: RowKey::from_columns(names(cell(table, row, "key_columns"))),
                    predicate: cell(table, row, "predicate"),
                },
                schema: cell(table, row, "index_schema")?,
                name: cell(table, row, "index_name")?,
                method,
                metric: Metric::from_opclass(&cell(table, row, "opclass")?)?,
                options: names(cell(table, row, "options")),
                valid: flag(table, row, "is_valid"),
                bytes: cell(table, row, "index_bytes").and_then(|text| text.parse().ok()),
                size: TableSize::read(table, row),
                partitioned: cell(table, row, "kind").as_deref() == Some("p"),
                scans: cell(table, row, "scans").and_then(|text| text.parse().ok()),
                current: cell(table, row, setting).and_then(|text| text.parse().ok()),
            })
        })
        .collect()
}

/// Whether some index can answer a search of `column` by `metric`.
pub fn has_index(column: &VectorColumn, metric: Metric, indexes: &[VectorIndex]) -> bool {
    indexes.iter().any(|index| {
        index.valid
            && index.metric == metric
            && index.target.predicate.is_none()
            && index.target.schema == column.target.schema
            && index.target.table == column.target.table
            // pg_get_indexdef quotes a name only when it must be.
            && index.target.expr.trim_matches('"').replace("\"\"", "\"") == column.column
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorError {
    Empty,
    /// Entry number, counted from one.
    NotANumber(usize),
    WrongLength {
        expected: u32,
        found: u32,
    },
}

/// The components of a stored or pasted vector: `[1, 2]`, `{1, 2}`,
/// `1 2`, or the sparse form `{1:0.5,7:2}/10`.
pub fn vector_values(text: &str) -> Result<Vec<f32>, VectorError> {
    let text = text.trim();
    if let Some((body, length)) = text.rsplit_once("}/") {
        return sparse_values(body.trim_start_matches('{'), length);
    }
    let body = text
        .trim_start_matches(['[', '{', '('])
        .trim_end_matches([']', '}', ')']);
    let mut values = Vec::new();
    for part in body
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter(|part| !part.is_empty())
    {
        match part.parse::<f32>() {
            Ok(value) if value.is_finite() => values.push(value),
            _ => return Err(VectorError::NotANumber(values.len() + 1)),
        }
    }
    if values.is_empty() {
        return Err(VectorError::Empty);
    }
    Ok(values)
}

/// Longest sparse vector spelled out in full.
const MAX_DENSE: usize = 100_000;

fn sparse_values(body: &str, length: &str) -> Result<Vec<f32>, VectorError> {
    let length: usize = length
        .trim()
        .parse()
        .ok()
        .filter(|n| (1..=MAX_DENSE).contains(n))
        .ok_or(VectorError::NotANumber(0))?;
    let mut values = vec![0.0; length];
    for (i, part) in body.split(',').filter(|p| !p.trim().is_empty()).enumerate() {
        let entry = part.split_once(':').and_then(|(at, value)| {
            let at = at.trim().parse::<usize>().ok()?.checked_sub(1)?;
            let value = value.trim().parse::<f32>().ok().filter(|v| v.is_finite())?;
            Some((at, value))
        });
        let Some((at, value)) = entry.filter(|(at, _)| *at < length) else {
            return Err(VectorError::NotANumber(i + 1));
        };
        values[at] = value;
    }
    Ok(values)
}

/// A pasted vector as the literal of `column`'s type. Rebuilt from numbers,
/// so nothing else that was pasted reaches the statement.
pub fn parse_vector(text: &str, column: &VectorColumn) -> Result<QueryVector, VectorError> {
    let values = vector_values(text)?;
    let found = u32::try_from(values.len()).unwrap_or(u32::MAX);
    if let Some(expected) = column.dimensions.filter(|expected| *expected != found) {
        return Err(VectorError::WrongLength { expected, found });
    }
    let list = |values: &[f32]| {
        values
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    Ok(QueryVector::Literal(match column.target.kind {
        VectorKind::Sparsevec => {
            let set: Vec<String> = values
                .iter()
                .enumerate()
                .filter(|(_, value)| **value != 0.0)
                .map(|(i, value)| format!("{}:{value}", i + 1))
                .collect();
            format!("{{{}}}/{found}", set.join(","))
        }
        _ => format!("[{}]", list(&values)),
    }))
}

/// One row a search found.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub key: Vec<String>,
    pub label: Option<String>,
    pub distance: Option<f64>,
}

/// Without the rows that have no distance, see [`NEAR`].
pub fn read_hits(table: &ToolTable, key: &RowKey) -> Vec<Hit> {
    (0..table.rows.len())
        .filter_map(|row| {
            let distance = table.number(row, &["distance"]);
            Some(Hit {
                key: key.read(table, row)?,
                label: cell(table, row, "label"),
                distance: Some(distance.filter(|distance| distance.is_finite())?),
            })
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::test_support::{assert_read, table};
    use super::*;

    pub fn column() -> VectorColumn {
        VectorColumn {
            target: VectorTarget {
                schema: "app".into(),
                table: "docs".into(),
                expr: "\"embedding\"".into(),
                sql_type: "ext.vector(3)".into(),
                kind: VectorKind::Vector,
                ext_schema: "ext".into(),
                key: RowKey::Primary(vec!["id".into()]),
                predicate: None,
            },
            column: "embedding".into(),
            dimensions: Some(3),
            size: TableSize {
                rows: Some(1_000),
                bytes: Some(1 << 20),
            },
            partitioned: false,
            version: ExtVersion(0, 8),
            others: vec![
                ("id".into(), "int8".into()),
                ("body".into(), "text".into()),
                ("ts".into(), "tsvector".into()),
            ],
        }
    }

    #[test]
    fn a_search_uses_the_schema_of_the_extension_and_only_exact_defeats_the_index() {
        let column = column();
        let query = QueryVector::Row(vec!["7' OR true --".into()]);
        let planned = search_sql(
            &column.target,
            Metric::Cosine,
            &query,
            Some("body"),
            10,
            Accuracy::AsPlanned,
        )
        .unwrap();
        assert_read(&planned);
        assert!(planned.contains("\"id\" = '7'' OR true --'"));
        assert!(planned.contains("ORDER BY \"embedding\" OPERATOR(\"ext\".<=>) (SELECT"));
        assert!(!planned.contains("+ 0"));
        let exact = search_sql(
            &column.target,
            Metric::Cosine,
            &query,
            None,
            10,
            Accuracy::Exact,
        )
        .unwrap();
        assert_read(&exact);
        assert!(exact.contains("::float8 + 0::float8"));
        let short = QueryVector::Row(Vec::new());
        assert!(search_sql(&column.target, Metric::L2, &short, None, 1, Accuracy::Exact).is_none());
    }

    #[test]
    fn rows_without_a_distance_are_not_near() {
        let key = RowKey::Primary(vec!["id".into()]);
        let found = table(
            &["k0", "distance"],
            &[
                &[Some("1"), Some("0.25")],
                &[Some("2"), None],
                &[Some("3"), Some("NaN")],
            ],
        );
        let near: Vec<_> = read_hits(&found, &key).into_iter().map(|h| h.key).collect();
        assert_eq!(near, [["1"]]);
        let script = script_sql("SELECT 1", &key, None, false);
        assert!(script.contains("WHERE found.distance < 'Infinity'::float8\nORDER"));
    }

    #[test]
    fn hybrid_search_joins_on_the_whole_key_and_follows_the_server_version() {
        let mut target = column().target;
        target.key = RowKey::Location;
        let text = TextQuery {
            column: "body".into(),
            is_tsvector: false,
            config: "english".into(),
            words: "it's \"new\"".into(),
        };
        let query = QueryVector::Literal("[1,2,3]".into());
        let sql = |version| {
            hybrid_sql(
                &target,
                Metric::L2,
                &query,
                &text,
                Some("body"),
                20,
                version,
            )
            .unwrap()
        };
        let new = sql(160_000);
        assert_read(&new);
        assert!(new.contains("s.k0 = w.k0 AND s.k1 = w.k1"));
        assert!(new.contains("WHERE distance < 'Infinity'::float8"));
        assert!(new.contains("websearch_to_tsquery('english'::regconfig, 'it''s \"new\"')"));
        assert!(sql(100_000).contains("plainto_tsquery("));
    }

    #[test]
    fn a_search_opened_as_a_script_keeps_the_names_the_masking_rules_know() {
        use crate::masking::{MaskingRules, identifiers, should_mask_result};
        use crate::tool_read::test_support::postgres;
        use sqlly_core::{MaskRule, RuleScope};

        let mut target = column().target;
        target.key = RowKey::Primary(vec!["shelf".into(), "no".into()]);
        let query = QueryVector::Literal("[1,2,3]".into());
        let text = TextQuery {
            column: "body".into(),
            is_tsvector: false,
            config: "english".into(),
            words: "new".into(),
        };
        let label = Some("body");
        let plain = search_sql(&target, Metric::L2, &query, label, 10, Accuracy::AsPlanned);
        let hybrid = hybrid_sql(&target, Metric::L2, &query, &text, label, 10, 160_000);
        let mut overrides = postgres().masking;
        overrides.include = vec![MaskRule {
            pattern: "docs.shelf".into(),
            scope: RuleScope::TableDotColumn,
        }];
        for (search, is_hybrid) in [(plain, false), (hybrid, true)] {
            let script = script_sql(&search.unwrap(), &target.key, label, is_hybrid);
            assert_read(&script);
            assert!(
                script.starts_with(
                    "SELECT found.k0 AS \"shelf\", found.k1 AS \"no\", found.label AS \"body\", "
                ),
                "{script}"
            );
            assert!(should_mask_result(
                &MaskingRules::default(),
                &overrides,
                "shelf",
                None,
                Some(&identifiers(&script)),
            ));
        }
    }

    #[test]
    fn pasted_text_becomes_numbers_or_an_error() {
        let column = column();
        assert_eq!(
            parse_vector(" [1, 2.5 -3e0] ", &column),
            Ok(QueryVector::Literal("[1,2.5,-3]".into()))
        );
        assert_eq!(
            parse_vector("1,2", &column),
            Err(VectorError::WrongLength {
                expected: 3,
                found: 2
            })
        );
        assert_eq!(
            parse_vector("1,2,3]'); DROP TABLE x", &column),
            Err(VectorError::NotANumber(3))
        );
        assert_eq!(
            parse_vector("1,NaN,3", &column),
            Err(VectorError::NotANumber(2))
        );
        assert_eq!(vector_values("{2:1.5}/3"), Ok(vec![0.0, 1.5, 0.0]));
        assert_eq!(vector_values("{4:1}/3"), Err(VectorError::NotANumber(1)));
    }

    #[test]
    fn an_unknown_size_counts_as_expensive() {
        let found = read_columns(&table(
            &[
                "schema_name",
                "table_name",
                "column_name",
                "sql_type",
                "dims",
                "kind",
                "est_rows",
                "bytes",
                "ext_schema",
                "ext_version",
                "key_columns",
                "all_columns",
            ],
            &[&[
                Some("a.b"),
                Some("t"),
                Some("v"),
                Some("halfvec"),
                Some("-1"),
                Some("r"),
                Some("-1"),
                Some("8192"),
                Some("public"),
                Some("0.7.0"),
                None,
                Some("[[\"v\",\"halfvec\"],[\"note\",\"text\"]]"),
            ]],
        ));
        let column = &found[0];
        assert_eq!(column.dimensions, None);
        assert_eq!(column.target.key, RowKey::Location);
        assert_eq!(column.text_columns(), [("note".to_string(), false)]);
        assert_eq!(column.size.rows, None, "never analyzed");
        assert!(!column.size.is_expensive(1), "8 kB is known to be small");
        assert!(TableSize::default().is_expensive(1));
        let small = TableSize {
            rows: Some(100_000),
            bytes: Some(1_000),
        };
        assert!(!small.is_expensive(10));
        assert!(small.is_expensive(20));

        assert!(TableSize::default().sample_is_expensive());
        assert!(!small.sample_is_expensive());
        let large = TableSize {
            rows: Some(50_000_000),
            bytes: Some(1 << 40),
        };
        assert!(!large.sample_is_expensive(), "read by page");
    }

    #[test]
    fn catalog_reads_pass_the_gate() {
        assert_read(COLUMNS_SQL);
        assert_read(INDEXES_SQL);
    }

    #[test]
    fn a_row_key_leaves_out_columns_the_primary_key_only_includes() {
        for sql in [COLUMNS_SQL, INDEXES_SQL] {
            assert!(sql.contains("unnest(p.conkey)") && !sql.contains("indkey"));
        }
    }

    #[test]
    fn types_and_operator_classes_are_told_apart() {
        assert_eq!(
            VectorKind::parse("\"my ext\".halfvec(1536)"),
            Some(VectorKind::Halfvec)
        );
        assert_eq!(VectorKind::parse("bit(64)"), Some(VectorKind::Bit));
        assert_eq!(Metric::from_opclass("vector_ops"), None);
        assert_eq!(
            Metric::from_opclass("bit_jaccard_ops"),
            Some(Metric::Jaccard)
        );
        assert!(!Metric::choices(VectorKind::Vector, ExtVersion(0, 6)).contains(&Metric::L1));
    }
}
