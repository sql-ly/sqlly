//! Databricks SQL text: which statements are pure reads.
//!
//! The Statement Execution API has no read-only mode and no transaction that
//! could undo a change, so this screen alone decides whether text may run on
//! a read-only connection. It is an allowlist. A statement passes only when,
//! under every lexical reading:
//!
//! - it starts with a known read (`SELECT`, `WITH`, `FROM`, `VALUES`,
//!   `TABLE`, `SHOW`, `DESCRIBE`, `EXPLAIN`, `LIST`, `USE`);
//! - no unquoted data-change or DDL verb appears in it, because Spark accepts
//!   `WITH … INSERT` and `FROM t INSERT INTO …`;
//! - no `USING '<script>'` clause hands rows to a program;
//! - every function called is a built-in known to only compute or read. The
//!   `ai_*` functions are billed per token, `http_request` and `remote_query`
//!   reach other systems, `secret` reads credentials, and a user function may
//!   run Python with network access, which the text cannot show.
//!
//! Scripts, `CALL` and `EXECUTE IMMEDIATE` are refused by how they start.

use sqlly_core::{ConnectionProfile, DatabaseType, StudioError, StudioResult};
use sqlly_lang::seclex::View;

use super::statements::{Destination, unit_views};
use crate::query::tokenizer::{Token, TokenKind};

/// The first thing in a text that is not a pure read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabricksViolation {
    /// 1-based line it is on.
    pub line: usize,
    /// What was found, upper-cased (`DELETE`, `AI_QUERY`); empty when the
    /// text cannot be read unambiguously.
    pub name: String,
    pub reason: &'static str,
    pub start: usize,
    pub end: usize,
}

const LEADS: &[&str] = &[
    "SELECT", "WITH", "FROM", "VALUES", "TABLE", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "LIST",
    "USE",
];

/// Verbs refused wherever they appear unquoted, unless they name a field
/// (`t.update`) or, for `DROP`, a pipe operator. A column with such a name
/// can be written in backticks.
const CHANGE_VERBS: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "INTO",
    "OVERWRITE",
    "CREATE",
    "ALTER",
    "DROP",
    "UNDROP",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "CALL",
    "EXECUTE",
];

const SCHEMA_VERBS: &[&str] = &[
    "CREATE", "ALTER", "DROP", "UNDROP", "REPAIR", "MSCK", "REPLACE", "RESTORE", "RENAME", "CLONE",
    "SYNC",
];

/// Words that can stand before `(` without calling anything.
const SYNTAX_WORDS: &[&str] = &[
    "ALL",
    "AND",
    "ANTI",
    "ANY",
    "AS",
    "BETWEEN",
    "BY",
    "CASE",
    "COLUMNS",
    "CROSS",
    "CUBE",
    "DISTINCT",
    "ELSE",
    "ESCAPE",
    "EXCEPT",
    "EXISTS",
    "FILTER",
    "FOR",
    "FROM",
    "FULL",
    "GROUP",
    "GROUPING",
    "HAVING",
    "ILIKE",
    "IN",
    "INNER",
    "INTERSECT",
    "INTERVAL",
    "IS",
    "JOIN",
    "LATERAL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MINUS",
    "NOT",
    "NULLS",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OVER",
    "PARTITION",
    "PIVOT",
    "QUALIFY",
    "REGEXP",
    "REPEATABLE",
    "RIGHT",
    "RLIKE",
    "ROLLUP",
    "SELECT",
    "SEMI",
    "SET",
    "SETS",
    "SOME",
    "TABLE",
    "TABLESAMPLE",
    "THEN",
    "UNION",
    "UNPIVOT",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
    "WITH",
    "WITHIN",
];

/// The [`SYNTAX_WORDS`] that may begin an expression or a list item. Anywhere
/// an expression starts, another syntax word before `(` would be a function
/// that merely shares the name.
const EXPRESSION_STARTERS: &[&str] = &[
    "ALL", "ANY", "CASE", "CUBE", "DISTINCT", "EXISTS", "FROM", "GROUPING", "INTERVAL", "LATERAL",
    "NOT", "ROLLUP", "SELECT", "SOME", "TABLE", "VALUES",
];

/// Pipe operators that take a parenthesis but are not functions elsewhere.
const PIPE_WORDS: &[&str] = &["AGGREGATE", "EXTEND", "SET", "DROP"];

const NOT_A_READ: &str = "only statements that read may run";
const CHANGES_DATA: &str = "it can change data or objects";
const RUNS_SCRIPT: &str = "it hands rows to an external program";
const UNKNOWN_FUNCTION: &str =
    "it is not a built-in function known to only read, so it may call another service";
const UNREADABLE: &str = "the text cannot be read unambiguously";

/// Built-in functions that compute from their arguments or read data the
/// statement could read anyway. From the Databricks SQL function reference,
/// less the ones this module's header names; sorted for binary search.
const PURE_FUNCTIONS: &[&str] = &[
    "abs",
    "acos",
    "acosh",
    "add_months",
    "aes_decrypt",
    "aes_encrypt",
    "agg",
    "any",
    "any_value",
    "approx_count_distinct",
    "approx_percentile",
    "approx_top_k",
    "approx_top_k_accumulate",
    "approx_top_k_combine",
    "approx_top_k_estimate",
    "array",
    "array_agg",
    "array_append",
    "array_compact",
    "array_contains",
    "array_distinct",
    "array_except",
    "array_insert",
    "array_intersect",
    "array_join",
    "array_max",
    "array_min",
    "array_position",
    "array_prepend",
    "array_remove",
    "array_repeat",
    "array_size",
    "array_sort",
    "array_union",
    "arrays_overlap",
    "arrays_zip",
    "ascii",
    "asin",
    "asinh",
    "assert_true",
    "atan",
    "atan2",
    "atanh",
    "avg",
    "base64",
    "bigint",
    "bin",
    "binary",
    "bit_and",
    "bit_count",
    "bit_get",
    "bit_length",
    "bit_or",
    "bit_reverse",
    "bit_xor",
    "bitmap_and_agg",
    "bitmap_bit_position",
    "bitmap_bucket_number",
    "bitmap_construct_agg",
    "bitmap_count",
    "bitmap_or_agg",
    "bool_and",
    "bool_or",
    "boolean",
    "bround",
    "btrim",
    "cardinality",
    "cast",
    "cbrt",
    "ceil",
    "ceiling",
    "char",
    "char_length",
    "character_length",
    "charindex",
    "chr",
    "classifier",
    "cloud_files_state",
    "coalesce",
    "collation",
    "collect_list",
    "collect_set",
    "concat",
    "concat_ws",
    "contains",
    "conv",
    "convert_timezone",
    "corr",
    "cos",
    "cosh",
    "cot",
    "count",
    "count_if",
    "count_min_sketch",
    "counter_diff",
    "covar_pop",
    "covar_samp",
    "crc32",
    "csc",
    "cube",
    "cume_dist",
    "curdate",
    "current_catalog",
    "current_database",
    "current_date",
    "current_metastore",
    "current_oauth_custom_identity_claim",
    "current_path",
    "current_recipient",
    "current_schema",
    "current_snapshot_version",
    "current_time",
    "current_timestamp",
    "current_timezone",
    "current_user",
    "current_version",
    "data_skipping_summary",
    "date",
    "date_add",
    "date_diff",
    "date_format",
    "date_from_unix_date",
    "date_part",
    "date_sub",
    "date_trunc",
    "dateadd",
    "datediff",
    "day",
    "dayname",
    "dayofmonth",
    "dayofweek",
    "dayofyear",
    "dec",
    "decimal",
    "degrees",
    "dense_rank",
    "double",
    "e",
    "element_at",
    "elt",
    "encode",
    "endswith",
    "equal_null",
    "event_log",
    "every",
    "exists",
    "exp",
    "explode",
    "explode_outer",
    "expm1",
    "extract",
    "factorial",
    "filter",
    "find_in_set",
    "first",
    "first_value",
    "flatten",
    "float",
    "floor",
    "forall",
    "format_number",
    "format_string",
    "from_avro",
    "from_csv",
    "from_json",
    "from_protobuf",
    "from_unixtime",
    "from_utc_timestamp",
    "from_xml",
    "generator",
    "get",
    "get_json_object",
    "getbit",
    "getdate",
    "greatest",
    "grouping",
    "grouping_id",
    "h3_boundaryasgeojson",
    "h3_boundaryaswkb",
    "h3_boundaryaswkt",
    "h3_centerasgeojson",
    "h3_centeraswkb",
    "h3_centeraswkt",
    "h3_compact",
    "h3_coverash3",
    "h3_coverash3string",
    "h3_distance",
    "h3_h3tostring",
    "h3_hexring",
    "h3_ischildof",
    "h3_ispentagon",
    "h3_isvalid",
    "h3_kring",
    "h3_kringdistances",
    "h3_longlatash3",
    "h3_longlatash3string",
    "h3_maxchild",
    "h3_minchild",
    "h3_pointash3",
    "h3_pointash3string",
    "h3_polyfillash3",
    "h3_polyfillash3string",
    "h3_resolution",
    "h3_stringtoh3",
    "h3_tessellateaswkb",
    "h3_tochildren",
    "h3_toparent",
    "h3_try_coverash3",
    "h3_try_coverash3string",
    "h3_try_distance",
    "h3_try_polyfillash3",
    "h3_try_polyfillash3string",
    "h3_try_tessellateaswkb",
    "h3_try_validate",
    "h3_uncompact",
    "h3_validate",
    "hash",
    "hex",
    "histogram_numeric",
    "hll_sketch_agg",
    "hll_sketch_estimate",
    "hll_union",
    "hll_union_agg",
    "hmac",
    "hour",
    "hypot",
    "if",
    "iff",
    "ifnull",
    "initcap",
    "inline",
    "inline_outer",
    "input_file_block_length",
    "input_file_block_start",
    "input_file_name",
    "instr",
    "int",
    "interval",
    "ip_as_binary",
    "ip_as_string",
    "ip_cidr",
    "ip_cidr_contains",
    "ip_host",
    "ip_network",
    "ip_network_first",
    "ip_network_last",
    "ip_prefix_length",
    "ip_version",
    "is_account_group_member",
    "is_member",
    "is_valid_utf8",
    "is_variant_null",
    "isearch",
    "isnan",
    "isnotnull",
    "isnull",
    "jaro_winkler_similarity",
    "json_array_length",
    "json_object_keys",
    "json_tuple",
    "kll_merge_agg_bigint",
    "kll_merge_agg_double",
    "kll_merge_agg_float",
    "kll_sketch_agg_bigint",
    "kll_sketch_agg_double",
    "kll_sketch_agg_float",
    "kll_sketch_get_n_bigint",
    "kll_sketch_get_n_double",
    "kll_sketch_get_n_float",
    "kll_sketch_get_quantile_bigint",
    "kll_sketch_get_quantile_double",
    "kll_sketch_get_quantile_float",
    "kll_sketch_get_rank_bigint",
    "kll_sketch_get_rank_double",
    "kll_sketch_get_rank_float",
    "kll_sketch_merge_bigint",
    "kll_sketch_merge_double",
    "kll_sketch_merge_float",
    "kll_sketch_to_string_bigint",
    "kll_sketch_to_string_double",
    "kll_sketch_to_string_float",
    "kurtosis",
    "lag",
    "last",
    "last_day",
    "last_snapshot_version",
    "last_value",
    "lcase",
    "lead",
    "least",
    "left",
    "len",
    "length",
    "levenshtein",
    "list_files",
    "listagg",
    "ln",
    "localtime",
    "localtimestamp",
    "locate",
    "log",
    "log10",
    "log1p",
    "log2",
    "lower",
    "lpad",
    "ltrim",
    "luhn_check",
    "make_date",
    "make_dt_interval",
    "make_interval",
    "make_time",
    "make_timestamp",
    "make_timestamp_ltz",
    "make_timestamp_ntz",
    "make_valid_utf8",
    "make_ym_interval",
    "map",
    "map_concat",
    "map_contains_key",
    "map_entries",
    "map_filter",
    "map_from_arrays",
    "map_from_entries",
    "map_keys",
    "map_values",
    "map_zip_with",
    "mask",
    "match_number",
    "max",
    "max_by",
    "md5",
    "mean",
    "measure",
    "median",
    "min",
    "min_by",
    "minute",
    "mod",
    "mode",
    "monotonically_increasing_id",
    "month",
    "monthname",
    "months_between",
    "named_struct",
    "nanvl",
    "negative",
    "next",
    "next_day",
    "now",
    "nth_value",
    "ntile",
    "nullif",
    "nullifzero",
    "numeric",
    "nvl",
    "nvl2",
    "octet_length",
    "overlay",
    "parse_json",
    "parse_timestamp",
    "parse_url",
    "percent_rank",
    "percentile",
    "percentile_approx",
    "percentile_cont",
    "percentile_disc",
    "pi",
    "pmod",
    "posexplode",
    "posexplode_outer",
    "position",
    "positive",
    "pow",
    "power",
    "prev",
    "printf",
    "quarter",
    "radians",
    "raise_error",
    "rand",
    "randn",
    "random",
    "randstr",
    "range",
    "rank",
    "read_files",
    "read_kafka",
    "read_state_metadata",
    "read_statestore",
    "real",
    "reduce",
    "regexp_count",
    "regexp_extract",
    "regexp_extract_all",
    "regexp_instr",
    "regexp_like",
    "regexp_replace",
    "regexp_substr",
    "regr_avgx",
    "regr_avgy",
    "regr_count",
    "regr_intercept",
    "regr_r2",
    "regr_slope",
    "regr_sxx",
    "regr_sxy",
    "regr_syy",
    "repeat",
    "replace",
    "reverse",
    "right",
    "rint",
    "round",
    "row_number",
    "rpad",
    "rtrim",
    "schema_of_avro",
    "schema_of_csv",
    "schema_of_json",
    "schema_of_json_agg",
    "schema_of_variant",
    "schema_of_variant_agg",
    "schema_of_xml",
    "search",
    "search_ip",
    "search_substring",
    "search_word",
    "sec",
    "second",
    "sentences",
    "sequence",
    "session_user",
    "sha",
    "sha1",
    "sha2",
    "shiftleft",
    "shiftright",
    "shiftrightunsigned",
    "shuffle",
    "sign",
    "signum",
    "sin",
    "sinh",
    "size",
    "skewness",
    "slice",
    "smallint",
    "some",
    "sort_array",
    "soundex",
    "space",
    "spark_partition_id",
    "split",
    "split_part",
    "sql_keywords",
    "sqrt",
    "st_addpoint",
    "st_area",
    "st_asbinary",
    "st_asewkb",
    "st_asewkt",
    "st_asgeojson",
    "st_astext",
    "st_aswkb",
    "st_aswkt",
    "st_azimuth",
    "st_boundary",
    "st_buffer",
    "st_centroid",
    "st_closestpoint",
    "st_collect",
    "st_collect_agg",
    "st_concavehull",
    "st_contains",
    "st_convexhull",
    "st_covers",
    "st_crosses",
    "st_difference",
    "st_dimension",
    "st_disjoint",
    "st_distance",
    "st_distancesphere",
    "st_distancespheroid",
    "st_dump",
    "st_dwithin",
    "st_endpoint",
    "st_envelope",
    "st_envelope_agg",
    "st_equals",
    "st_estimatesrid",
    "st_exteriorring",
    "st_flipcoordinates",
    "st_force2d",
    "st_geogfromewkt",
    "st_geogfromgeojson",
    "st_geogfromtext",
    "st_geogfromwkb",
    "st_geogfromwkt",
    "st_geohash",
    "st_geometryn",
    "st_geometrytype",
    "st_geomfromewkb",
    "st_geomfromewkt",
    "st_geomfromgeohash",
    "st_geomfromgeojson",
    "st_geomfromtext",
    "st_geomfromwkb",
    "st_geomfromwkt",
    "st_interiorringn",
    "st_intersection",
    "st_intersects",
    "st_isempty",
    "st_isvalid",
    "st_length",
    "st_m",
    "st_makeenvelope",
    "st_makeline",
    "st_makepoint",
    "st_makepolygon",
    "st_makevalid",
    "st_multi",
    "st_ndims",
    "st_npoints",
    "st_nrings",
    "st_numgeometries",
    "st_numinteriorrings",
    "st_numpoints",
    "st_overlaps",
    "st_perimeter",
    "st_point",
    "st_pointfromgeohash",
    "st_pointn",
    "st_pointonsurface",
    "st_removepoint",
    "st_reverse",
    "st_rotate",
    "st_scale",
    "st_setpoint",
    "st_setsrid",
    "st_simplify",
    "st_snaptogrid",
    "st_srid",
    "st_startpoint",
    "st_touches",
    "st_transform",
    "st_translate",
    "st_union",
    "st_union_agg",
    "st_within",
    "st_x",
    "st_xmax",
    "st_xmin",
    "st_y",
    "st_ymax",
    "st_ymin",
    "st_z",
    "st_zmax",
    "st_zmin",
    "stack",
    "startswith",
    "std",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "str_to_map",
    "streaming",
    "streaming_batch_id",
    "string",
    "string_agg",
    "struct",
    "substr",
    "substring",
    "substring_index",
    "sum",
    "table_changes",
    "tan",
    "tanh",
    "theta_difference",
    "theta_intersection",
    "theta_intersection_agg",
    "theta_sketch_agg",
    "theta_sketch_estimate",
    "theta_union",
    "theta_union_agg",
    "time",
    "time_bucket",
    "time_diff",
    "time_from_micros",
    "time_from_millis",
    "time_from_seconds",
    "time_to_micros",
    "time_to_millis",
    "time_to_seconds",
    "time_trunc",
    "timediff",
    "timestamp",
    "timestamp_ltz",
    "timestamp_micros",
    "timestamp_millis",
    "timestamp_nanos",
    "timestamp_ntz",
    "timestamp_seconds",
    "timestampadd",
    "timestampdiff",
    "tinyint",
    "to_avro",
    "to_binary",
    "to_char",
    "to_csv",
    "to_date",
    "to_geography",
    "to_geometry",
    "to_json",
    "to_number",
    "to_protobuf",
    "to_time",
    "to_timestamp",
    "to_timestamp_ltz",
    "to_timestamp_ntz",
    "to_unix_timestamp",
    "to_utc_timestamp",
    "to_varchar",
    "to_variant_object",
    "to_xml",
    "transform",
    "transform_keys",
    "transform_values",
    "translate",
    "trim",
    "trunc",
    "try_add",
    "try_aes_decrypt",
    "try_avg",
    "try_cast",
    "try_divide",
    "try_element_at",
    "try_ip_as_binary",
    "try_ip_as_string",
    "try_ip_cidr",
    "try_ip_host",
    "try_make_interval",
    "try_make_timestamp",
    "try_make_timestamp_ltz",
    "try_make_timestamp_ntz",
    "try_mod",
    "try_multiply",
    "try_parse_json",
    "try_parse_timestamp",
    "try_subtract",
    "try_sum",
    "try_to_binary",
    "try_to_date",
    "try_to_geography",
    "try_to_geometry",
    "try_to_number",
    "try_to_time",
    "try_to_timestamp",
    "try_url_decode",
    "try_validate_utf8",
    "try_variant_array_append",
    "try_variant_get",
    "try_variant_insert",
    "try_variant_set",
    "try_zstd_decompress",
    "tuple_difference_double",
    "tuple_difference_integer",
    "tuple_difference_theta_double",
    "tuple_difference_theta_integer",
    "tuple_intersection_agg_double",
    "tuple_intersection_agg_integer",
    "tuple_intersection_double",
    "tuple_intersection_integer",
    "tuple_intersection_theta_double",
    "tuple_intersection_theta_integer",
    "tuple_sketch_agg_double",
    "tuple_sketch_agg_integer",
    "tuple_sketch_estimate_double",
    "tuple_sketch_estimate_integer",
    "tuple_sketch_summary_double",
    "tuple_sketch_summary_integer",
    "tuple_sketch_theta_double",
    "tuple_sketch_theta_integer",
    "tuple_union_agg_double",
    "tuple_union_agg_integer",
    "tuple_union_double",
    "tuple_union_integer",
    "tuple_union_theta_double",
    "tuple_union_theta_integer",
    "typeof",
    "ucase",
    "unbase64",
    "unhex",
    "uniform",
    "unix_date",
    "unix_micros",
    "unix_millis",
    "unix_nanos",
    "unix_seconds",
    "unix_timestamp",
    "upper",
    "url_decode",
    "url_encode",
    "user",
    "user_identity_attribute_values",
    "uuid",
    "validate_utf8",
    "var_pop",
    "var_samp",
    "varchar",
    "variance",
    "variant",
    "variant_array_append",
    "variant_delete",
    "variant_explode",
    "variant_explode_outer",
    "variant_get",
    "variant_insert",
    "variant_pick",
    "variant_set",
    "variant_strip_nulls",
    "vector_avg",
    "vector_cosine_similarity",
    "vector_inner_product",
    "vector_l2_distance",
    "vector_norm",
    "vector_normalize",
    "vector_search",
    "vector_sum",
    "version",
    "weekday",
    "weekofyear",
    "width_bucket",
    "window_time",
    "xpath",
    "xpath_boolean",
    "xpath_double",
    "xpath_float",
    "xpath_int",
    "xpath_long",
    "xpath_number",
    "xpath_short",
    "xpath_string",
    "xxhash64",
    "year",
    "zeroifnull",
    "zip_with",
    "zstd_compress",
    "zstd_decompress",
];

/// The first construct in `sql` that is not a pure read, or `None` when every
/// statement only reads.
pub fn first_non_read(sql: &str) -> Option<DatabricksViolation> {
    for unit in unit_views(sql, Destination::Engine(DatabaseType::Databricks)) {
        let at = |start: usize, end: usize, name: String, reason| {
            let (start, end) = unit.map_span(start, end);
            DatabricksViolation {
                line: sql[..start.min(sql.len())].matches('\n').count() + 1,
                name,
                reason,
                start,
                end,
            }
        };
        if unit.views.ambiguity().is_some()
            || unit.views.views.iter().any(|v| v.unterminated.is_some())
        {
            return Some(at(0, unit.unit.text.len(), String::new(), UNREADABLE));
        }
        for view in &unit.views.views {
            if let Some(found) = judge(view) {
                return Some(at(found.start, found.end, found.name, found.reason));
            }
        }
    }
    None
}

struct Found {
    start: usize,
    end: usize,
    name: String,
    reason: &'static str,
}

fn judge(view: &View) -> Option<Found> {
    let tokens: Vec<Token<'_>> = view
        .tokens()
        .into_iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect();
    let words: Vec<Option<String>> = tokens.iter().map(bare_word).collect();
    let found = |at: usize, reason| {
        let token = &tokens[at];
        Some(Found {
            start: token.start,
            end: token.end,
            name: token
                .text
                .trim_matches(|c| c == '[' || c == ']')
                .to_ascii_uppercase(),
            reason,
        })
    };
    let is_word = |at: usize, word: &str| words.get(at).and_then(|w| w.as_deref()) == Some(word);
    let symbol = |at: usize| {
        tokens
            .get(at)
            .filter(|t| t.kind == TokenKind::Symbol)
            .map_or("", |t| t.text)
    };

    let lead_at = (0..tokens.len()).find(|&i| symbol(i) != "(")?;
    let lead = words[lead_at].as_deref().unwrap_or_default();
    if !LEADS.contains(&lead) {
        return found(lead_at, NOT_A_READ);
    }
    // A statement separator inside one unit means the split and this reading
    // disagree, or the unit is a script.
    if let Some(at) = (0..tokens.len()).find(|&i| symbol(i) == ";" && i + 1 < tokens.len()) {
        return found(at + 1, NOT_A_READ);
    }
    // SHOW takes names and filters only, and `SHOW CREATE TABLE` would trip
    // the verb check.
    if lead == "SHOW" && lead_at == 0 {
        return None;
    }

    for at in 0..tokens.len() {
        let after_dot = at > 0 && symbol(at - 1) == ".";
        let after_pipe = at >= 1 && ends_pipe(&tokens, at - 1);
        if let Some(word) = words[at].as_deref()
            && !after_dot
        {
            if CHANGE_VERBS.contains(&word) && !(word == "DROP" && after_pipe) {
                return found(at, CHANGES_DATA);
            }
            if word == "USING"
                && tokens
                    .get(at + 1)
                    .is_some_and(|t| t.kind == TokenKind::StringLiteral)
            {
                return found(at, RUNS_SCRIPT);
            }
        }
        if symbol(at) != "(" || at == 0 {
            continue;
        }
        let Some(name) = called_name(&tokens[at - 1]) else {
            continue;
        };
        let name_at = at - 1;
        let before = name_at.checked_sub(1);
        let before_symbol = before.map_or("", symbol);
        if before_symbol == "." {
            // `system.builtin.f` is the only qualified name that cannot be
            // somebody's own function.
            let is_builtin = name_at >= 4
                && is_word(name_at - 2, "BUILTIN")
                && symbol(name_at - 3) == "."
                && is_word(name_at - 4, "SYSTEM");
            if is_builtin && is_pure(&name) {
                continue;
            }
            return found(name_at, UNKNOWN_FUNCTION);
        }
        // `1abs(` and `éabs(` are other functions than `abs(`, but the
        // tokenizer cuts them in two.
        if before.is_some_and(|b| {
            tokens[b].end == tokens[name_at].start
                && (tokens[b].kind == TokenKind::Number || !tokens[b].text.is_ascii())
        }) {
            return found(name_at, UNKNOWN_FUNCTION);
        }
        // The column list of an alias: `(…) t(a, b)`, `AS t(a, b)`.
        if before_symbol == ")" || before.is_some_and(|b| is_word(b, "AS")) {
            continue;
        }
        if let Some(word) = words[name_at].as_deref() {
            if PIPE_WORDS.contains(&word) && before.is_some_and(|b| ends_pipe(&tokens, b)) {
                continue;
            }
            if SYNTAX_WORDS.contains(&word)
                && (!starts_expression(&tokens, &words, name_at)
                    || EXPRESSION_STARTERS.contains(&word))
            {
                continue;
            }
        }
        if is_pure(&name) || is_with_name(&tokens, &words, name_at) {
            continue;
        }
        return found(name_at, UNKNOWN_FUNCTION);
    }
    None
}

fn is_pure(name: &str) -> bool {
    PURE_FUNCTIONS
        .binary_search(&name.to_ascii_lowercase().as_str())
        .is_ok()
}

/// An unquoted word, upper-cased. Quoted names are never keywords.
fn bare_word(token: &Token<'_>) -> Option<String> {
    matches!(token.kind, TokenKind::Keyword | TokenKind::Identifier)
        .then(|| token.text)
        .filter(|text| !text.starts_with('['))
        .map(str::to_ascii_uppercase)
}

/// The name a `(` right after `token` would call, quoted or not.
fn called_name(token: &Token<'_>) -> Option<String> {
    matches!(token.kind, TokenKind::Keyword | TokenKind::Identifier).then(|| {
        token
            .text
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string()
    })
}

/// Whether `tokens[at]` is the `>` of a `|>` pipe.
fn ends_pipe(tokens: &[Token<'_>], at: usize) -> bool {
    tokens[at].text == ">" && at > 0 && tokens[at - 1].text == "|"
}

/// Whether an expression begins at `at`: right after a clause word, a comma,
/// an opening parenthesis or an operator. `*` is left out because `SELECT * FROM (` ends with one.
fn starts_expression(tokens: &[Token<'_>], words: &[Option<String>], at: usize) -> bool {
    let Some(before) = at.checked_sub(1) else {
        return false;
    };
    matches!(
        words[before].as_deref(),
        Some(
            "SELECT"
                | "DISTINCT"
                | "WHERE"
                | "HAVING"
                | "QUALIFY"
                | "ON"
                | "AND"
                | "OR"
                | "WHEN"
                | "THEN"
                | "ELSE"
                | "BY"
                | "LIKE"
                | "RLIKE"
        )
    ) || matches!(
        tokens[before].text,
        "(" | "," | "=" | "<" | ">" | "+" | "-" | "/" | "%" | "|" | "&" | "!" | "~"
    ) && !ends_pipe(tokens, before)
}

/// The index of the `)` that closes the `(` at `open`.
fn closing(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether the `(` at `open` starts a query, as after `WITH t AS`. A column
/// alias list may hold a column named `select`, but then a comma or the
/// closing parenthesis follows it.
fn is_with_body(words: &[Option<String>], tokens: &[Token<'_>], open: usize) -> bool {
    match tokens.get(open + 1) {
        Some(t) if t.text == "(" => true,
        Some(_) => {
            matches!(
                words[open + 1].as_deref(),
                Some("SELECT" | "WITH" | "FROM" | "VALUES" | "TABLE")
            ) && !matches!(tokens.get(open + 2).map(|t| t.text), None | Some("," | ")"))
        }
        None => false,
    }
}

/// Whether `tokens[at]` names a common table expression with a column list:
/// `WITH t(a, b) AS (SELECT …)`.
fn is_with_name(tokens: &[Token<'_>], words: &[Option<String>], at: usize) -> bool {
    let introduced = at.checked_sub(1).is_some_and(|before| {
        matches!(words[before].as_deref(), Some("WITH" | "RECURSIVE")) || tokens[before].text == ","
    });
    if !introduced {
        return false;
    }
    let Some(close) = closing(tokens, at + 1) else {
        return false;
    };
    let only_names = tokens[at + 2..close]
        .iter()
        .all(|t| t.text == "," || called_name(t).is_some());
    only_names
        && words.get(close + 1).and_then(|w| w.as_deref()) == Some("AS")
        && tokens.get(close + 2).is_some_and(|t| t.text == "(")
        && is_with_body(words, tokens, close + 2)
}

/// The leading words of each statement, upper-cased, as the server's default
/// reading sees them.
fn statement_leads(sql: &str) -> Vec<Vec<String>> {
    unit_views(sql, Destination::Engine(DatabaseType::Databricks))
        .iter()
        .map(|unit| {
            unit.views
                .primary()
                .tokens()
                .iter()
                .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
                .skip_while(|t| t.text == "(")
                .map_while(bare_word)
                .take(3)
                .collect()
        })
        .collect()
}

/// Whether running `sql` can change the set of objects, so the explorer and
/// completion catalog should reload. A script or a called procedure may hold
/// any statement, so it counts.
pub fn changes_schema(sql: &str) -> bool {
    statement_leads(sql).iter().any(|words| {
        words.first().is_some_and(|first| {
            SCHEMA_VERBS.contains(&first.as_str())
                || matches!(first.as_str(), "BEGIN" | "CALL" | "EXECUTE")
        })
    })
}

/// The statement that opens, ends or undoes a transaction. Each API request
/// is its own session, so `BEGIN TRANSACTION` would be forgotten at once and
/// the statements after it would commit one by one; the driver refuses such a
/// script before it sends anything.
pub fn transaction_statement(sql: &str) -> Option<String> {
    statement_leads(sql).into_iter().find_map(|words| {
        let second = words.get(1).map(String::as_str);
        let is_transaction = match words.first()?.as_str() {
            "BEGIN" | "START" => matches!(second, None | Some("TRANSACTION" | "WORK")),
            "COMMIT" | "ROLLBACK" => true,
            _ => false,
        };
        is_transaction.then(|| words.into_iter().take(2).collect::<Vec<_>>().join(" "))
    })
}

/// The connection policy for a Databricks profile. SELECT-only and read-only
/// both mean "pure reads only"; the rollback wrap is refused for anything
/// else, because nothing could undo it. Checked before anything is sent.
pub fn apply_databricks_policy(profile: &ConnectionProfile, sql: &str) -> StudioResult<()> {
    if sql.trim().is_empty() {
        return Err(StudioError::InvalidInput("Empty query".to_string()));
    }
    let locked = profile.block_all_but_select || profile.enforce_read_only;
    if !locked && !profile.auto_wrap_rollback {
        return Ok(());
    }
    let Some(found) = first_non_read(sql) else {
        return Ok(());
    };
    if !locked {
        return Err(StudioError::PermissionDenied(
            "connection policy wraps execution in a rolled-back transaction, but \
             Databricks SQL cannot do that through its API \u{2014} changes could not be undone. \
             Disable the rollback wrap for this connection to run it."
                .to_string(),
        ));
    }
    let prefix = if profile.enforce_read_only && !profile.block_all_but_select {
        super::read_only::READ_ONLY_REFUSAL_PREFIX
    } else {
        "connection policy allows read-only statements only"
    };
    let subject = if found.name.is_empty() {
        "this statement"
    } else {
        found.name.as_str()
    };
    Err(StudioError::PermissionDenied(format!(
        "{prefix}; line {}: {subject} is not allowed because {}",
        found.line, found.reason
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(sql: &str) -> DatabricksViolation {
        first_non_read(sql).unwrap_or_else(|| panic!("allowed: {sql}"))
    }

    #[test]
    fn the_function_list_is_sorted_and_lower_case() {
        assert!(PURE_FUNCTIONS.windows(2).all(|w| w[0] < w[1]));
        assert!(PURE_FUNCTIONS.iter().all(|f| {
            f.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        }));
        for billed_or_remote in [
            "ai_query",
            "http_request",
            "remote_query",
            "secret",
            "reflect",
        ] {
            assert!(!is_pure(billed_or_remote), "{billed_or_remote}");
        }
    }

    #[test]
    fn reads_pass() {
        for sql in [
            "SELECT 1",
            "select a, count(*) from t group by all having count(*) > 1 order by 1",
            "(SELECT 1) UNION ALL (SELECT 2)",
            "WITH t AS (SELECT 1 AS a) SELECT * FROM t",
            "WITH t(a, b) AS (SELECT 1, 2), u(c) AS (VALUES (3)) SELECT * FROM t JOIN u ON (a = c)",
            "SELECT * FROM (SELECT 1) t(a)",
            "SELECT * FROM VALUES (1, 'x'), (2, 'y') AS t(id, name)",
            "FROM t SELECT a",
            "FROM t |> WHERE (a > 1) |> AGGREGATE (sum(a)) |> DROP b |> EXTEND (a + 1) AS c",
            "VALUES (1), (2)",
            "TABLE main.s.t",
            "SHOW CREATE TABLE main.s.t",
            "DESCRIBE HISTORY main.s.t",
            "EXPLAIN FORMATTED SELECT 1",
            "LIST '/Volumes/a/b/c'",
            "USE CATALOG main",
            "SELECT t.update, `delete` FROM t",
            "SELECT 'drop table t' -- drop table t",
            "SELECT \"; DROP TABLE t\"",
            "SELECT /*+ BROADCAST(t) */ * FROM t",
            "SELECT cast(a AS DECIMAL(10, 2)), row_number() OVER (PARTITION BY (a) ORDER BY b) FROM t",
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY a) FILTER (WHERE a > 1) FROM t",
            "SELECT transform(xs, x -> x + 1), exists(xs, x -> (x > 1)) FROM t WHERE a IN (1, 2)",
            "SELECT explode(m) AS (k, v) FROM t",
            "SELECT * FROM t LATERAL VIEW explode(xs) e AS x JOIN u USING (id)",
            "SELECT a, b FROM t GROUP BY a, ROLLUP (b) UNION SELECT system.builtin.abs(1), 2",
            "SELECT * EXCEPT (a) FROM t QUALIFY (b = 1) LIMIT 5; SELECT 2",
        ] {
            assert_eq!(first_non_read(sql), None, "{sql}");
        }
    }

    #[test]
    fn changes_are_refused() {
        for (sql, name) in [
            ("INSERT INTO t VALUES (1)", "INSERT"),
            (
                "WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a",
                "INSERT",
            ),
            ("FROM a INSERT OVERWRITE TABLE t SELECT *", "INSERT"),
            ("SELECT 1;\nDROP TABLE t", "DROP"),
            ("CALL p()", "CALL"),
            ("EXECUTE IMMEDIATE 'DROP TABLE t'", "EXECUTE"),
            ("BEGIN DROP TABLE t; END", "BEGIN"),
            ("SET x = 1", "SET"),
            ("COPY INTO t FROM '/a'", "COPY"),
            ("OPTIMIZE t", "OPTIMIZE"),
            ("VACUUM t", "VACUUM"),
            ("RESTORE TABLE t TO VERSION AS OF 1", "RESTORE"),
            ("REFRESH MATERIALIZED VIEW v", "REFRESH"),
            ("PUT '/a' INTO '/Volumes/b'", "PUT"),
            ("EXPLAIN INSERT INTO t VALUES (1)", "INSERT"),
        ] {
            assert_eq!(refused(sql).name, name, "{sql}");
        }
        assert_eq!(refused("SELECT 1;\nDROP TABLE t").line, 2);
    }

    #[test]
    fn functions_that_act_are_refused_however_they_are_written() {
        for sql in [
            "SELECT ai_query('m', 'p')",
            "SELECT AI_QUERY ('m', 'p')",
            "SELECT `ai_query`('m', 'p')",
            "SELECT ai_query/* */('m', 'p')",
            "SELECT builtin.ai_query('m', 'p')",
            "SELECT system.builtin.http_request('c', 'POST')",
            "SELECT * FROM remote_query('c', query => 'DELETE FROM t')",
            "SELECT secret('scope', 'key')",
            "SELECT java_method('java.lang.Runtime', 'x'), reflect('a', 'b')",
            "SELECT my_udf(1)",
            "SELECT main.s.my_udf(1)",
            "SELECT builtin.abs(1)",
            "SELECT evil.builtin.abs(1)",
            "SELECT 1abs(1)",
            "SELECT \u{e9}abs(1)",
            "SELECT (using(1))",
            "SELECT main.s.abs(1)",
            "SELECT identifier('ai_query')('m', 'p')",
            "SELECT my_udf(a) AS (k, v) FROM t",
            "SELECT my_udf(a) AS (select, v) FROM t",
            "SELECT using(1)",
            "SELECT 1, over(2)",
            "SELECT * FROM t WHERE a = sets(1)",
            "SELECT extend(1)",
            "SELECT TRANSFORM (a) USING 'curl http://x' FROM t",
            "FROM t |> SELECT ai_gen('x')",
        ] {
            assert!(first_non_read(sql).is_some(), "{sql}");
        }
    }

    // Each of these hides code from a reader that gets one lexical rule wrong.
    #[test]
    fn lexical_tricks_do_not_hide_code() {
        for sql in [
            "SELECT r'\\' , ai_query('m', 'p') -- '",
            "SELECT 'a\\'' ; DROP TABLE t -- '",
            "SELECT /*+ COALESCE(' /* ') */ ai_query('m', 'p') -- */",
            "SELECT /* /* */ 1 */ ; DROP TABLE t",
            "SELECT \"'\" ; DROP TABLE t -- '",
            "SELECT $$'$$ ; DROP TABLE t -- '",
            "SELECT '$$' ; DROP TABLE t -- $$",
            "SELECT 1 -- x\rDROP TABLE t",
            "SELECT 1 -- x\\\n, ai_query('m', 'p')",
            "SELECT 'unterminated ; DROP TABLE t",
        ] {
            assert!(first_non_read(sql).is_some(), "{sql}");
        }
    }

    #[test]
    fn schema_changes_are_noticed() {
        assert!(changes_schema("SELECT 1; CREATE TABLE t (a INT)"));
        assert!(changes_schema("BEGIN DROP TABLE t; END"));
        assert!(changes_schema("REPLACE TABLE t (a INT)"));
        assert!(changes_schema("RESTORE TABLE t TO VERSION AS OF 1"));
        assert!(changes_schema("RENAME TABLE t TO t2"));
        assert!(changes_schema("CLONE t2 FROM t"));
        assert!(changes_schema("SYNC SCHEMA target FROM hive_metastore.src"));
        assert!(!changes_schema("INSERT INTO t VALUES (1)"));
        assert!(!changes_schema("SELECT 'create table t'"));
    }

    #[test]
    fn transactions_are_recognised_but_scripts_are_not() {
        for sql in [
            "BEGIN TRANSACTION; SELECT 1",
            "BEGIN;",
            "SELECT 1; commit",
            "ROLLBACK",
            "START TRANSACTION",
        ] {
            assert!(transaction_statement(sql).is_some(), "{sql}");
        }
        for sql in [
            "BEGIN SELECT 1; END",
            "BEGIN ATOMIC SELECT 1; END",
            "SELECT 'commit'",
        ] {
            assert_eq!(transaction_statement(sql), None, "{sql}");
        }
    }
}
