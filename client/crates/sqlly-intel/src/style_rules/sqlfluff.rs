//! Turns a SQLFluff configuration into a style file, and names every setting
//! it could not carry over.
//!
//! Reads `.sqlfluff`, `setup.cfg` and `tox.ini` (INI) and the
//! `[tool.sqlfluff…]` tables of `pyproject.toml`. Setting names and values
//! follow
//! <https://docs.sqlfluff.com/en/stable/configuration/default_configuration.html>.

use std::collections::BTreeMap;

use sqlly_lang::sqlformat::SqlDialect;

use super::rule::Rule;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The style file.
    pub style: String,
    pub left_out: Vec<LeftOut>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    /// The setting as SQLFluff names it, with its value.
    pub setting: String,
    pub reason: Reason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// SQLly has no setting or rule for it.
    NoMatch,
    /// The formatter always lays out the whole file.
    WholeFile,
    /// SQLly has the setting, but not this value.
    Value,
}

impl Reason {
    pub fn summary(self) -> &'static str {
        match self {
            Self::NoMatch => "SQLly has nothing that matches it",
            Self::WholeFile => "the formatter always lays out the whole file",
            Self::Value => "SQLly does not have this value",
        }
    }
}

/// SQLFluff's code, its older code, its name, and the rule that matches.
const RULES: &[(&str, &str, &str, Rule)] = &[
    ("AL02", "L012", "aliasing.column", Rule::ColumnAliasAs),
    ("AL03", "L013", "aliasing.expression", Rule::ExpressionAlias),
    ("AM02", "L033", "ambiguous.union", Rule::UnionDistinct),
    ("AM04", "L044", "ambiguous.column_count", Rule::SelectStar),
    ("AM05", "L051", "ambiguous.join", Rule::JoinType),
    (
        "AM06",
        "L054",
        "ambiguous.column_references",
        Rule::PositionalReference,
    ),
    (
        "AM08",
        "",
        "ambiguous.join_condition",
        Rule::JoinWithoutCondition,
    ),
    (
        "AM09",
        "",
        "ambiguous.order_by_limit",
        Rule::LimitWithoutOrder,
    ),
    ("CV01", "L061", "convention.not_equal", Rule::NotEqual),
    ("CV05", "L049", "convention.is_null", Rule::NullComparison),
    (
        "RF02",
        "L027",
        "references.qualification",
        Rule::UnqualifiedColumn,
    ),
];

struct Setting {
    /// Section parts below `sqlfluff`, joined with `:`.
    section: String,
    key: String,
    value: String,
}

/// `None` when the text has no SQLFluff section.
pub fn import(text: &str) -> Option<Import> {
    let settings = settings(text)?;
    let mut left_out = Vec::new();
    let mut dialect = SqlDialect::AutoDetect;
    let mut format: BTreeMap<&str, String> = BTreeMap::new();
    let mut not_equal = None;
    let mut allowed: Option<Vec<String>> = None;
    let mut excluded = Vec::new();
    let mut warnings = Vec::new();
    let mut column_as = true;
    let mut join_kinds = true;

    for s in &settings {
        let value = s.value.to_lowercase();
        let mut miss = |reason| {
            left_out.push(LeftOut {
                setting: s.shown(),
                reason,
            });
        };
        match (s.section.as_str(), s.key.as_str()) {
            ("" | "core", "dialect") => match dialect_of(&value) {
                Some(d) => dialect = d,
                None => miss(Reason::Value),
            },
            ("" | "core", "templater") => {
                // The linter reads around Jinja without being told to.
                if !matches!(value.as_str(), "raw" | "jinja" | "dbt") {
                    miss(Reason::NoMatch);
                }
            }
            ("" | "core", "rules") => allowed = Some(list(&value)),
            ("" | "core", "exclude_rules") => excluded = list(&value),
            ("" | "core", "warnings") => warnings = list(&value),
            ("" | "core", "max_line_length") => match value.parse::<i64>() {
                Ok(n) if n <= 0 => {
                    format.insert("maxLineLength", "0".into());
                }
                Ok(n) if (40..=500).contains(&n) => {
                    format.insert("maxLineLength", n.to_string());
                }
                _ => miss(Reason::Value),
            },
            ("indentation", "indent_unit") => match value.as_str() {
                "space" => {
                    format.insert("indentStyle", "spaces".into());
                }
                "tab" => {
                    format.insert("indentStyle", "tabs".into());
                }
                _ => miss(Reason::Value),
            },
            ("indentation", "tab_space_size") => match value.parse::<i64>() {
                Ok(n) if (1..=8).contains(&n) => {
                    format.insert("indentWidth", n.to_string());
                }
                _ => miss(Reason::Value),
            },
            ("layout:type:comma", "line_position") => match value.as_str() {
                "leading" | "trailing" => {
                    format.insert("commaStyle", value.clone());
                }
                _ => miss(Reason::Value),
            },
            ("layout:type:binary_operator", "line_position") => match value.as_str() {
                "leading" => {
                    format.insert("booleanOperatorPlacement", "lineLeading".into());
                }
                "trailing" => {
                    format.insert("booleanOperatorPlacement", "lineTrailing".into());
                }
                _ => miss(Reason::Value),
            },
            ("rules:capitalisation.keywords", "capitalisation_policy") => {
                match value.as_str() {
                    "upper" => format.insert("keywordCase", "uppercase".into()),
                    "lower" => format.insert("keywordCase", "lowercase".into()),
                    "capitalise" => format.insert("keywordCase", "titleCase".into()),
                    _ => {
                        miss(Reason::Value);
                        None
                    }
                };
            }
            ("rules:capitalisation.functions", "extended_capitalisation_policy") => {
                match value.as_str() {
                    "upper" => format.insert("functionCase", "uppercase".into()),
                    "lower" => format.insert("functionCase", "lowercase".into()),
                    _ => {
                        miss(Reason::Value);
                        None
                    }
                };
            }
            ("rules:convention.not_equal", "preferred_not_equal_style") => match value.as_str() {
                "c_style" => not_equal = Some("!="),
                "ansi" => not_equal = Some("<>"),
                _ => miss(Reason::Value),
            },
            ("rules:aliasing.column", "aliasing") => match value.as_str() {
                "explicit" => {}
                _ => {
                    column_as = false;
                    miss(Reason::Value);
                }
            },
            ("rules:ambiguous.join", "fully_qualify_join_types") => match value.as_str() {
                "inner" => {}
                other => {
                    join_kinds = other == "both";
                    miss(Reason::Value);
                }
            },
            _ => miss(Reason::NoMatch),
        }
    }

    // Which rules run. Codes, older codes, names and groups all count.
    let all = allowed
        .as_ref()
        .is_none_or(|a| a.is_empty() || a.iter().any(|n| n == "all" || n == "none"));
    let core = allowed
        .as_ref()
        .is_some_and(|a| a.iter().any(|n| n == "core"));
    let names = |list: &[String], entry: &(&str, &str, &str, Rule)| {
        let group = entry.2.split('.').next().unwrap_or("");
        list.iter().any(|n| {
            n.eq_ignore_ascii_case(entry.0)
                || (!entry.1.is_empty() && n.eq_ignore_ascii_case(entry.1))
                || n == entry.2
                || n == group
        })
    };
    let mut levels: BTreeMap<usize, &str> = BTreeMap::new();
    for entry in RULES {
        // `core` is a list SQLFluff keeps and may change, so it counts as all
        // of them: a rule too many shows up, one too few would not.
        let on = all || core || names(allowed.as_deref().unwrap_or(&[]), entry);
        let on = on
            && !names(&excluded, entry)
            && (column_as || entry.3 != Rule::ColumnAliasAs)
            && (join_kinds || entry.3 != Rule::JoinType);
        let level = match (on, names(&warnings, entry)) {
            (false, _) => "off",
            (true, true) => "warning",
            (true, false) => "error",
        };
        levels.insert(entry.3.index(), level);
    }
    for (key, list) in [
        ("rules", allowed.as_deref().unwrap_or(&[])),
        ("exclude_rules", &excluded[..]),
        ("warnings", &warnings[..]),
    ] {
        for name in list {
            let one = std::slice::from_ref(name);
            if matches!(name.as_str(), "all" | "core" | "none")
                || RULES.iter().any(|entry| names(one, entry))
            {
                continue;
            }
            let layout = ["lt", "cp", "layout", "capitalisation"]
                .iter()
                .any(|p| name.starts_with(p));
            let reason = match (layout, key) {
                (true, "rules") => continue,
                (true, _) => Reason::WholeFile,
                // Leaving out a rule SQLly does not have changes nothing.
                (false, "exclude_rules") => continue,
                (false, _) => Reason::NoMatch,
            };
            left_out.push(LeftOut {
                setting: format!("{key} = {name}"),
                reason,
            });
        }
    }

    let mut style = String::from("# Made from a SQLFluff configuration.\nversion: 1\n");
    if dialect != SqlDialect::AutoDetect {
        style.push_str(&format!("dialect: {}\n", dialect.as_str()));
    }
    style.push_str("\nformat:\n  preset: default\n");
    for (key, value) in &format {
        style.push_str(&format!("  {key}: {value}\n"));
    }
    style.push_str(
        "\n# Rules SQLFluff does not have start off. Turn them on when you are ready.\nrules:\n",
    );
    for rule in Rule::ALL {
        let level = match rule {
            Rule::Format | Rule::Suppression => "error",
            _ => levels.get(&rule.index()).copied().unwrap_or("off"),
        };
        match (rule, not_equal) {
            (Rule::NotEqual, Some(op)) => style.push_str(&format!(
                "  not-equal:\n    severity: {level}\n    operator: \"{op}\"\n"
            )),
            _ => style.push_str(&format!("  {}: {level}\n", rule.id())),
        }
    }
    Some(Import { style, left_out })
}

impl Setting {
    fn shown(&self) -> String {
        if self.section.is_empty() {
            format!("{} = {}", self.key, self.value)
        } else {
            format!("[{}] {} = {}", self.section, self.key, self.value)
        }
    }
}

fn list(value: &str) -> Vec<String> {
    value
        .split([',', '\n'])
        .map(|v| {
            v.trim()
                .trim_matches(['"', '\'', '[', ']', ' '])
                .to_string()
        })
        .filter(|v| !v.is_empty())
        .collect()
}

fn dialect_of(name: &str) -> Option<SqlDialect> {
    Some(match name {
        "ansi" => SqlDialect::AutoDetect,
        "postgres" | "greenplum" | "materialize" => SqlDialect::Postgresql,
        "mysql" | "mariadb" => SqlDialect::Mysql,
        "sqlite" => SqlDialect::Sqlite,
        "tsql" => SqlDialect::Tsql,
        "oracle" => SqlDialect::Oracle,
        "bigquery" => SqlDialect::Bigquery,
        "snowflake" => SqlDialect::Snowflake,
        "redshift" => SqlDialect::Redshift,
        "databricks" | "sparksql" => SqlDialect::Databricks,
        "clickhouse" => SqlDialect::ClickHouse,
        _ => return None,
    })
}

/// The section below `sqlfluff`, or `None` for a section of another tool.
fn section(header: &str) -> Option<String> {
    let clean = header.replace(['"', '\''], "");
    if let Some(rest) = clean.strip_prefix("tool.sqlfluff") {
        let rest = rest.trim_start_matches('.');
        // `rules.capitalisation.keywords`: only the first dot separates.
        return Some(match rest.split_once('.') {
            Some(("rules", name)) => format!("rules:{name}"),
            _ => rest.replace('.', ":"),
        });
    }
    let rest = clean.strip_prefix("sqlfluff")?;
    match rest.strip_prefix(':') {
        Some(name) => Some(name.to_string()),
        None => rest.is_empty().then(String::new),
    }
}

fn settings(text: &str) -> Option<Vec<Setting>> {
    let mut out: Vec<Setting> = Vec::new();
    let mut current: Option<String> = None;
    let mut found = false;
    // The last line set a value that indented lines below it continue.
    let mut continues = false;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let body = line.trim();
        if body.is_empty() || body.starts_with(['#', ';']) {
            continue;
        }
        if !line.starts_with([' ', '\t'])
            && let Some(header) = body.strip_prefix('[').and_then(|h| h.strip_suffix(']'))
        {
            current = section(header.trim());
            found |= current.is_some();
            continues = false;
            continue;
        }
        let Some(section) = &current else {
            continue;
        };
        if continues && (line.starts_with([' ', '\t']) || body == "]") {
            if let Some(last) = out.last_mut() {
                last.value.push('\n');
                last.value.push_str(body);
            }
            continue;
        }
        let Some((key, value)) = body.split_once('=') else {
            continue;
        };
        let value = value.split(" #").next().unwrap_or("").trim();
        out.push(Setting {
            section: section.clone(),
            key: key.trim().to_lowercase(),
            value: value.trim_matches(['"', '\'']).to_string(),
        });
        continues = true;
    }
    found.then_some(out)
}
