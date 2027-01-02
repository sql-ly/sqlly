//! What a DuckDB function is called in each warehouse, and DuckDB's types.
//!
//! A function or type that is not here is reported, never passed through: a
//! name that exists on both sides can still mean something else.

use super::Target;

/// One function: DuckDB's names, how many arguments the row covers, and per
/// target (Snowflake, BigQuery, Databricks, Redshift, ClickHouse) a name, or
/// a template with `$1`, `$2`, `$3`. An empty cell has no direct form.
struct Row(&'static [&'static str], usize, usize, [&'static str; 5]);

const MANY: usize = usize::MAX;

#[rustfmt::skip]
const FUNCTIONS: &[Row] = &[
    // Aggregates
    Row(&["sum"], 1, 1, ["SUM", "SUM", "sum", "SUM", "sum"]),
    Row(&["min"], 1, 1, ["MIN", "MIN", "min", "MIN", "min"]),
    Row(&["max"], 1, 1, ["MAX", "MAX", "max", "MAX", "max"]),
    // Redshift averages whole numbers to a whole number; DuckDB does not.
    Row(&["avg", "mean"], 1, 1, ["AVG", "AVG", "avg", "AVG(CAST($1 AS DOUBLE PRECISION))", "avg"]),
    Row(&["count"], 1, 1, ["COUNT", "COUNT", "count", "COUNT", "count"]),
    Row(&["count_if", "countif"], 1, 1, ["COUNT_IF", "COUNTIF", "count_if", "", "countIf"]),
    Row(&["any_value"], 1, 1, ["ANY_VALUE", "ANY_VALUE", "any_value", "ANY_VALUE", "any"]),
    Row(&["arg_max", "argmax", "max_by"], 2, 2, ["MAX_BY", "MAX_BY", "max_by", "", "argMax"]),
    Row(&["arg_min", "argmin", "min_by"], 2, 2, ["MIN_BY", "MIN_BY", "min_by", "", "argMin"]),
    Row(&["bool_and"], 1, 1, ["BOOLAND_AGG", "LOGICAL_AND", "bool_and", "BOOL_AND", ""]),
    Row(&["bool_or"], 1, 1, ["BOOLOR_AGG", "LOGICAL_OR", "bool_or", "BOOL_OR", ""]),
    Row(&["stddev", "stddev_samp"], 1, 1, ["STDDEV_SAMP", "STDDEV_SAMP", "stddev_samp", "STDDEV_SAMP", "stddevSamp"]),
    Row(&["stddev_pop"], 1, 1, ["STDDEV_POP", "STDDEV_POP", "stddev_pop", "STDDEV_POP", "stddevPop"]),
    Row(&["variance", "var_samp"], 1, 1, ["VAR_SAMP", "VAR_SAMP", "var_samp", "VAR_SAMP", "varSamp"]),
    Row(&["var_pop"], 1, 1, ["VAR_POP", "VAR_POP", "var_pop", "VAR_POP", "varPop"]),
    Row(&["corr"], 2, 2, ["CORR", "CORR", "corr", "", "corr"]),
    Row(&["median"], 1, 1, ["MEDIAN", "", "median", "MEDIAN", "quantileExactInclusive(0.5)"]),
    Row(&["approx_count_distinct"], 1, 1, ["APPROX_COUNT_DISTINCT", "APPROX_COUNT_DISTINCT", "approx_count_distinct", "", "uniq"]),
    // Window functions
    Row(&["row_number"], 0, 0, ["ROW_NUMBER", "ROW_NUMBER", "row_number", "ROW_NUMBER", "row_number"]),
    Row(&["rank"], 0, 0, ["RANK", "RANK", "rank", "RANK", "rank"]),
    Row(&["dense_rank"], 0, 0, ["DENSE_RANK", "DENSE_RANK", "dense_rank", "DENSE_RANK", "dense_rank"]),
    Row(&["percent_rank"], 0, 0, ["PERCENT_RANK", "PERCENT_RANK", "percent_rank", "PERCENT_RANK", ""]),
    Row(&["cume_dist"], 0, 0, ["CUME_DIST", "CUME_DIST", "cume_dist", "CUME_DIST", ""]),
    Row(&["ntile"], 1, 1, ["NTILE", "NTILE", "ntile", "NTILE", "ntile"]),
    Row(&["lag"], 1, 3, ["LAG", "LAG", "lag", "", ""]),
    Row(&["lag"], 1, 2, ["LAG", "LAG", "lag", "LAG", ""]),
    Row(&["lead"], 1, 3, ["LEAD", "LEAD", "lead", "", ""]),
    Row(&["lead"], 1, 2, ["LEAD", "LEAD", "lead", "LEAD", ""]),
    Row(&["first_value"], 1, 1, ["FIRST_VALUE", "FIRST_VALUE", "first_value", "FIRST_VALUE", "first_value"]),
    Row(&["last_value"], 1, 1, ["LAST_VALUE", "LAST_VALUE", "last_value", "LAST_VALUE", "last_value"]),
    // Conditions
    Row(&["coalesce"], 1, MANY, ["COALESCE", "COALESCE", "coalesce", "COALESCE", "coalesce"]),
    Row(&["ifnull"], 2, 2, ["COALESCE", "COALESCE", "coalesce", "COALESCE", "coalesce"]),
    Row(&["nullif"], 2, 2, ["NULLIF", "NULLIF", "nullif", "NULLIF", "nullIf"]),
    Row(&["if"], 3, 3, ["IFF", "IF", "if", "CASE WHEN $1 THEN $2 ELSE $3 END", "if"]),
    Row(&["greatest"], 1, MANY, ["GREATEST", "GREATEST", "greatest", "GREATEST", "greatest"]),
    Row(&["least"], 1, MANY, ["LEAST", "LEAST", "least", "LEAST", "least"]),
    // Numbers
    Row(&["abs"], 1, 1, ["ABS", "ABS", "abs", "ABS", "abs"]),
    Row(&["round"], 1, 2, ["ROUND", "ROUND", "round", "ROUND", "round"]),
    Row(&["floor"], 1, 1, ["FLOOR", "FLOOR", "floor", "FLOOR", "floor"]),
    Row(&["ceil", "ceiling"], 1, 1, ["CEIL", "CEIL", "ceil", "CEIL", "ceil"]),
    Row(&["trunc"], 1, 1, ["TRUNC", "TRUNC", "", "TRUNC", "trunc"]),
    Row(&["sqrt"], 1, 1, ["SQRT", "SQRT", "sqrt", "SQRT", "sqrt"]),
    Row(&["exp"], 1, 1, ["EXP", "EXP", "exp", "EXP", "exp"]),
    Row(&["ln"], 1, 1, ["LN", "LN", "ln", "LN", "log"]),
    Row(&["log", "log10"], 1, 1, ["LOG(10, $1)", "LOG10", "log10", "LOG", "log10"]),
    Row(&["pow", "power"], 2, 2, ["POWER", "POWER", "power", "POWER", "pow"]),
    Row(&["mod"], 2, 2, ["MOD", "MOD", "mod", "MOD", "($1 % $2)"]),
    Row(&["sign"], 1, 1, ["SIGN", "SIGN", "sign", "SIGN", "sign"]),
    // Text
    Row(&["lower", "lcase"], 1, 1, ["LOWER", "LOWER", "lower", "LOWER", "lowerUTF8"]),
    Row(&["upper", "ucase"], 1, 1, ["UPPER", "UPPER", "upper", "UPPER", "upperUTF8"]),
    Row(&["trim"], 1, 1, ["TRIM", "TRIM", "trim", "TRIM", "trimBoth"]),
    Row(&["ltrim"], 1, 1, ["LTRIM", "LTRIM", "ltrim", "LTRIM", "trimLeft"]),
    Row(&["rtrim"], 1, 1, ["RTRIM", "RTRIM", "rtrim", "RTRIM", "trimRight"]),
    Row(&["length", "len", "char_length", "character_length"], 1, 1, ["LENGTH", "LENGTH", "length", "LEN", "lengthUTF8"]),
    Row(&["replace"], 3, 3, ["REPLACE", "REPLACE", "replace", "REPLACE", "replaceAll"]),
    Row(&["reverse"], 1, 1, ["REVERSE", "REVERSE", "reverse", "REVERSE", "reverseUTF8"]),
    Row(&["repeat"], 2, 2, ["REPEAT", "REPEAT", "repeat", "REPEAT", "repeat"]),
    Row(&["substring", "substr"], 2, 3, ["SUBSTR", "SUBSTR", "substring", "SUBSTRING", "substringUTF8"]),
    Row(&["left"], 2, 2, ["LEFT", "LEFT", "left", "LEFT", "leftUTF8"]),
    Row(&["right"], 2, 2, ["RIGHT", "RIGHT", "right", "RIGHT", "rightUTF8"]),
    Row(&["lpad"], 3, 3, ["LPAD", "LPAD", "lpad", "LPAD", "leftPadUTF8"]),
    Row(&["rpad"], 3, 3, ["RPAD", "RPAD", "rpad", "RPAD", "rightPadUTF8"]),
    Row(&["split_part"], 3, 3, ["SPLIT_PART", "", "split_part", "SPLIT_PART", ""]),
    Row(&["strpos", "instr"], 2, 2, ["POSITION($2, $1)", "STRPOS", "instr", "STRPOS", "positionUTF8"]),
    Row(&["contains"], 2, 2, ["CONTAINS", "(STRPOS($1, $2) > 0)", "contains", "(STRPOS($1, $2) > 0)", "(position($1, $2) > 0)"]),
    Row(&["starts_with"], 2, 2, ["STARTSWITH", "STARTS_WITH", "startswith", "(LEFT($1, LEN($2)) = $2)", "startsWith"]),
    Row(&["ends_with", "suffix"], 2, 2, ["ENDSWITH", "ENDS_WITH", "endswith", "(RIGHT($1, LEN($2)) = $2)", "endsWith"]),
    Row(&["regexp_matches"], 2, 2, ["(REGEXP_INSTR($1, $2) > 0)", "REGEXP_CONTAINS", "($1 RLIKE $2)", "($1 ~ $2)", "match"]),
    Row(&["md5"], 1, 1, ["MD5", "TO_HEX(MD5($1))", "md5", "MD5", "lower(hex(MD5($1)))"]),
    // Dates
    Row(&["current_date", "today"], 0, 0, ["CURRENT_DATE", "CURRENT_DATE", "current_date", "CURRENT_DATE$", "today"]),
    Row(&["now", "current_timestamp", "get_current_timestamp"], 0, 0, ["CURRENT_TIMESTAMP", "CURRENT_TIMESTAMP", "current_timestamp", "GETDATE", "now"]),
    Row(&["last_day"], 1, 1, ["LAST_DAY", "LAST_DAY", "last_day", "LAST_DAY", "toLastDayOfMonth"]),
    Row(&["make_date"], 3, 3, ["DATE_FROM_PARTS", "DATE", "make_date", "", "makeDate32"]),
];

/// The call in `target`, or `None` when there is no direct form.
pub(super) fn call(name: &str, args: &[String], target: Target) -> Option<String> {
    let form = FUNCTIONS
        .iter()
        .filter(|row| row.0.contains(&name) && (row.1..=row.2).contains(&args.len()))
        .map(|row| row.3[target as usize])
        .find(|form| !form.is_empty())?;
    if let Some(bare) = form.strip_suffix('$') {
        return Some(bare.to_string());
    }
    if !form.contains('$') {
        return Some(format!("{form}({})", args.join(", ")));
    }
    // One pass, so that a `$2` inside an argument is left alone.
    let mut out = String::new();
    let mut chars = form.chars();
    while let Some(c) = chars.next() {
        if c == '$' {
            let at = chars.next()?.to_digit(10)? as usize;
            out.push_str(args.get(at.checked_sub(1)?)?);
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// A DuckDB type in `target`.
pub(super) fn data_type(duck: &str, target: Target) -> Option<String> {
    let upper = duck.trim().to_ascii_uppercase();
    let (base, params) = match upper.split_once('(') {
        Some((base, rest)) => {
            let (params, after) = rest.split_once(')')?;
            // `TIMESTAMP(3) WITH TIME ZONE` keeps what follows.
            (format!("{}{after}", base.trim_end()), params.trim())
        }
        None => (upper.clone(), ""),
    };
    #[rustfmt::skip]
    let forms: [&str; 5] = match base.as_str() {
        "VARCHAR" | "TEXT" | "STRING" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" | "BPCHAR" | "NVARCHAR" => {
            ["VARCHAR", "STRING", "STRING", "VARCHAR(65535)", "String"]
        }
        "BOOLEAN" | "BOOL" => ["BOOLEAN", "BOOL", "BOOLEAN", "BOOLEAN", "Bool"],
        "TINYINT" => ["SMALLINT", "INT64", "TINYINT", "SMALLINT", "Int8"],
        "SMALLINT" | "INT2" => ["SMALLINT", "INT64", "SMALLINT", "SMALLINT", "Int16"],
        "INTEGER" | "INT" | "INT4" => ["INTEGER", "INT64", "INT", "INTEGER", "Int32"],
        "BIGINT" | "INT8" => ["BIGINT", "INT64", "BIGINT", "BIGINT", "Int64"],
        "HUGEINT" => ["NUMBER(38, 0)", "BIGNUMERIC", "DECIMAL(38, 0)", "DECIMAL(38, 0)", "Int128"],
        "REAL" | "FLOAT" | "FLOAT4" => ["FLOAT", "FLOAT64", "FLOAT", "REAL", "Float32"],
        "DOUBLE" | "DOUBLE PRECISION" | "FLOAT8" => ["DOUBLE", "FLOAT64", "DOUBLE", "DOUBLE PRECISION", "Float64"],
        "DATE" => ["DATE", "DATE", "DATE", "DATE", "Date32"],
        "TIMESTAMP" | "DATETIME" | "TIMESTAMP WITHOUT TIME ZONE" => {
            ["TIMESTAMP_NTZ", "DATETIME", "TIMESTAMP_NTZ", "TIMESTAMP", "DateTime64(6)"]
        }
        "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => {
            ["TIMESTAMP_TZ", "TIMESTAMP", "TIMESTAMP", "TIMESTAMPTZ", "DateTime64(6, 'UTC')"]
        }
        "DECIMAL" | "NUMERIC" | "DEC" => {
            let (precision, scale) = if params.is_empty() {
                (18, 3)
            } else {
                let (p, s) = params.split_once(',').unwrap_or((params, "0"));
                (p.trim().parse::<u32>().ok()?, s.trim().parse::<u32>().ok()?)
            };
            let name = match target {
                Target::Snowflake => "NUMBER",
                Target::BigQuery if scale <= 9 && precision.checked_sub(scale)? <= 29 => "NUMERIC",
                Target::BigQuery => "BIGNUMERIC",
                Target::Databricks | Target::Redshift => "DECIMAL",
                Target::ClickHouse => "Decimal",
            };
            return Some(format!("{name}({precision}, {scale})"));
        }
        _ => return None,
    };
    Some(forms[target as usize].to_string())
}

fn base_type(duck: &str) -> String {
    let upper = duck.trim().to_ascii_uppercase();
    upper
        .split('(')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Whether a cast to this type can lose the digits after the point.
pub(super) fn drops_digits(duck: &str) -> bool {
    matches!(
        base_type(duck).as_str(),
        "TINYINT"
            | "SMALLINT"
            | "INT2"
            | "INTEGER"
            | "INT"
            | "INT4"
            | "BIGINT"
            | "INT8"
            | "HUGEINT"
            | "DECIMAL"
            | "NUMERIC"
            | "DEC"
    )
}

/// Whether reading this type from text depends on the session's time zone.
pub(super) fn has_zone(duck: &str) -> bool {
    let upper = duck.to_ascii_uppercase();
    upper.starts_with("TIMESTAMPTZ") || upper.contains("WITH TIME ZONE")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_fill_once_and_arity_counts() {
        let args = |list: &[&str]| -> Vec<String> { list.iter().map(|a| a.to_string()).collect() };
        assert_eq!(
            call("strpos", &args(&["'$2'", "b"]), Target::Snowflake).unwrap(),
            "POSITION(b, '$2')"
        );
        assert_eq!(call("trim", &args(&["a", "'x'"]), Target::BigQuery), None);
        assert_eq!(
            call("lag", &args(&["a", "1"]), Target::Redshift).unwrap(),
            "LAG(a, 1)"
        );
        assert_eq!(call("lag", &args(&["a", "1", "0"]), Target::Redshift), None);
        assert_eq!(call("list_aggregate", &[], Target::BigQuery), None);
        assert_eq!(
            call("current_date", &[], Target::Redshift).unwrap(),
            "CURRENT_DATE"
        );
    }

    #[test]
    fn types_per_target() {
        assert_eq!(
            data_type("decimal(38, 12)", Target::BigQuery).unwrap(),
            "BIGNUMERIC(38, 12)"
        );
        assert_eq!(
            data_type("DECIMAL", Target::Redshift).unwrap(),
            "DECIMAL(18, 3)"
        );
        assert_eq!(
            data_type("VARCHAR(10)", Target::ClickHouse).unwrap(),
            "String"
        );
        assert_eq!(data_type("INTEGER[]", Target::BigQuery), None);
        assert_eq!(data_type("STRUCT(a INT)", Target::Snowflake), None);
    }
}
