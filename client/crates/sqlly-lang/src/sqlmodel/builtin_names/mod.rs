//! The names of each dialect's built-in (system) functions and data types,
//! so the formatter can tell `GETDATE()` from a user's `dbo.fnTotals()` and
//! `nvarchar` from a user's `dbo.OrderIdList`, and only ever re-case the
//! system ones.
//!
//! `data.rs` is generated from the IntelliSense builtin catalog
//! (`sqlly-intel/data/builtins/*.json`), which this crate cannot depend on
//! and which is far too large to embed in the online formatter's wasm. A
//! sqlly-intel test fails when the two drift; regenerate with
//! `SQLLY_REGEN_BUILTIN_NAMES=1 cargo test -p sqlly-intel builtin_names_match_catalog`.

mod data;
mod warehouse;

use std::cmp::Ordering;
use std::sync::OnceLock;

use super::{DatabaseType, Dialect};

const DIALECTS: [Dialect; 5] = [
    Dialect::SqlServer,
    Dialect::Postgres,
    Dialect::MySql,
    Dialect::Oracle,
    Dialect::Sqlite,
];

/// Every built-in function name of `dialect` (common entries included),
/// ASCII-uppercased and sorted. `@@` globals are left out: they are never
/// called with parentheses.
pub fn builtin_function_names(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::SqlServer => data::SQLSERVER_FUNCTIONS,
        Dialect::Postgres => data::POSTGRES_FUNCTIONS,
        Dialect::MySql => data::MYSQL_FUNCTIONS,
        Dialect::Oracle => data::ORACLE_FUNCTIONS,
        Dialect::Sqlite => data::SQLITE_FUNCTIONS,
    }
}

/// Every built-in function name of `server` (common entries included),
/// ASCII-uppercased and sorted. ClickHouse gets its own catalog rather than
/// MySQL's.
pub fn builtin_function_names_for_server(server: DatabaseType) -> &'static [&'static str] {
    if server == DatabaseType::ClickHouse {
        data::CLICKHOUSE_FUNCTIONS
    } else {
        builtin_function_names(server.family())
    }
}

/// Every built-in data type name of `dialect`, ASCII-uppercased and sorted.
pub fn builtin_type_names(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::SqlServer => data::SQLSERVER_TYPES,
        Dialect::Postgres => data::POSTGRES_TYPES,
        Dialect::MySql => data::MYSQL_TYPES,
        Dialect::Oracle => data::ORACLE_TYPES,
        Dialect::Sqlite => data::SQLITE_TYPES,
    }
}

/// Every built-in data type name of `server`, ASCII-uppercased and sorted.
pub fn builtin_type_names_for_server(server: DatabaseType) -> &'static [&'static str] {
    if server == DatabaseType::ClickHouse {
        data::CLICKHOUSE_TYPES
    } else {
        builtin_type_names(server.family())
    }
}

/// Zero-allocation comparison between an already-ASCII-uppercase table entry
/// and `candidate` folded to ASCII uppercase on the fly.
#[inline]
fn ascii_cmp_upper(upper_entry: &str, candidate: &str) -> Ordering {
    let eb = upper_entry.as_bytes();
    let cb = candidate.as_bytes();
    let len = eb.len().min(cb.len());
    for i in 0..len {
        let ord = eb[i].cmp(&cb[i].to_ascii_uppercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    eb.len().cmp(&cb.len())
}

#[inline]
fn contains(names: &[&str], name: &str) -> bool {
    names
        .binary_search_by(|&entry| ascii_cmp_upper(entry, name))
        .is_ok()
}

fn all_builtin_function_names() -> &'static [&'static str] {
    static ALL: OnceLock<Vec<&'static str>> = OnceLock::new();
    ALL.get_or_init(|| {
        let cap: usize = DIALECTS
            .iter()
            .map(|&d| builtin_function_names(d).len())
            .sum::<usize>()
            + data::CLICKHOUSE_FUNCTIONS.len()
            + warehouse::WAREHOUSE_FUNCTIONS.len();
        let mut merged = Vec::with_capacity(cap);
        for d in DIALECTS {
            merged.extend_from_slice(builtin_function_names(d));
        }
        merged.extend_from_slice(data::CLICKHOUSE_FUNCTIONS);
        merged.extend_from_slice(warehouse::WAREHOUSE_FUNCTIONS);
        merged.sort_unstable();
        merged.dedup();
        merged
    })
}

fn all_builtin_type_names() -> &'static [&'static str] {
    static ALL: OnceLock<Vec<&'static str>> = OnceLock::new();
    ALL.get_or_init(|| {
        let cap: usize = DIALECTS
            .iter()
            .map(|&d| builtin_type_names(d).len())
            .sum::<usize>()
            + data::CLICKHOUSE_TYPES.len();
        let mut merged = Vec::with_capacity(cap);
        for d in DIALECTS {
            merged.extend_from_slice(builtin_type_names(d));
        }
        merged.extend_from_slice(data::CLICKHOUSE_TYPES);
        merged.sort_unstable();
        merged.dedup();
        merged
    })
}

/// Whether `name` is a built-in function of `dialect`. Case-insensitive.
pub fn is_builtin_function(dialect: Dialect, name: &str) -> bool {
    contains(builtin_function_names(dialect), name)
}

const CLICKHOUSE_COMBINATORS: &[&str] = &[
    "MergeState",
    "OrDefault",
    "Resample",
    "Distinct",
    "ForEach",
    "OrNull",
    "ArgMin",
    "ArgMax",
    "Array",
    "State",
    "Merge",
    "If",
];

/// Whether `name` is a built-in function of `server`. Case-insensitive, plus
/// ClickHouse's case-sensitive aggregate combinator suffixes.
pub fn is_builtin_function_for_server(server: DatabaseType, name: &str) -> bool {
    if contains(builtin_function_names_for_server(server), name) {
        return true;
    }
    if server == DatabaseType::ClickHouse {
        let mut rest = name;
        for _ in 0..8 {
            let Some(&suffix) = CLICKHOUSE_COMBINATORS
                .iter()
                .find(|&&comb| rest.len() > comb.len() && rest.ends_with(comb))
            else {
                break;
            };
            rest = &rest[..rest.len() - suffix.len()];
            if contains(data::CLICKHOUSE_FUNCTIONS, rest) {
                return true;
            }
        }
    }
    false
}

/// Whether `name` is a built-in function of any supported dialect, or of
/// BigQuery, Snowflake or Redshift, for input whose engine has no catalog
/// of its own or is only a guess. Case-insensitive.
pub fn is_builtin_function_in_any_dialect(name: &str) -> bool {
    contains(all_builtin_function_names(), name)
}

/// Whether `name` is a built-in data type of `dialect`. Case-insensitive.
pub fn is_builtin_type(dialect: Dialect, name: &str) -> bool {
    contains(builtin_type_names(dialect), name)
}

/// Whether `name` is a built-in data type of `server`. Case-insensitive.
pub fn is_builtin_type_for_server(server: DatabaseType, name: &str) -> bool {
    contains(builtin_type_names_for_server(server), name)
}

/// Whether `name` is a built-in data type of any supported dialect.
/// Case-insensitive.
pub fn is_builtin_type_in_any_dialect(name: &str) -> bool {
    contains(all_builtin_type_names(), name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_sorted_uppercase_and_unique() {
        for d in DIALECTS {
            for names in [
                builtin_function_names(d),
                builtin_type_names(d),
                data::CLICKHOUSE_FUNCTIONS,
                data::CLICKHOUSE_TYPES,
                warehouse::WAREHOUSE_FUNCTIONS,
            ] {
                assert!(!names.is_empty(), "{d:?}");
                assert!(
                    names.windows(2).all(|w| w[0] < w[1]),
                    "{d:?} not sorted/unique"
                );
                assert!(names.iter().all(|n| *n == n.to_ascii_uppercase()), "{d:?}");
            }
        }
    }

    #[test]
    fn lookups_are_case_insensitive_and_dialect_specific() {
        assert!(is_builtin_function(Dialect::SqlServer, "getdate"));
        assert!(is_builtin_function(Dialect::SqlServer, "GetDate"));
        assert!(is_builtin_function(Dialect::Postgres, "date_trunc"));
        assert!(!is_builtin_function(Dialect::SqlServer, "date_trunc"));
        assert!(is_builtin_function_in_any_dialect("date_trunc"));
        assert!(!is_builtin_function_in_any_dialect("fnGetCustomerTotals"));
        assert!(is_builtin_function_in_any_dialect("timestamp_sub"));
        assert!(is_builtin_function_in_any_dialect("IFF"));
        assert!(is_builtin_type(Dialect::SqlServer, "Hierarchyid"));
        assert!(is_builtin_type(Dialect::Postgres, "jsonb"));
        assert!(!is_builtin_type_in_any_dialect("OrderIdList"));
    }
}
