//! MCP tools: warehouse schema compare, dependencies and migration checks.
//! They take SQL text and give text back: no connection, no write.

use serde_json::json;
use sqlly_fabric::schema::compare::{
    Effect, compare, deploy_script, likely_renames, likely_table_renames,
};
use sqlly_fabric::schema::depends::dependencies;
use sqlly_fabric::schema::migrate::analyze;
use sqlly_fabric::schema::parse::parse_script;
use sqlly_fabric::schema::samples;
use sqlly_fabric::schema::script::unscripted_keys;

use crate::fabric_cmd::schema::lint;

fn pretty(value: &serde_json::Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|e| e.to_string())
}

/// `sql`, or the sample when that is asked for.
fn pick(sql: Option<String>, sample: bool, name: &str, instead: &str) -> Result<String, String> {
    match sql.filter(|text| !text.trim().is_empty()) {
        Some(text) => Ok(text),
        None if sample => Ok(instead.to_string()),
        None => Err(format!(
            "`{name}` is empty: pass CREATE statements, or set `sample`"
        )),
    }
}

/// `fabric_schema_compare`
pub async fn handle_schema_compare(
    source_sql: Option<String>,
    target_sql: Option<String>,
    sample: bool,
) -> Result<String, String> {
    let source = parse_script(&pick(source_sql, sample, "source_sql", samples::DEV)?);
    let target = parse_script(&pick(target_sql, sample, "target_sql", samples::TEST)?);
    let changes = compare(&source.catalog, &target.catalog);
    let renames: Vec<_> = likely_renames(&source.catalog, &changes, &target.catalog)
        .into_iter()
        .map(|(table, old, new, statement)| {
            json!({ "table": table, "from": old, "to": new, "statement": statement })
        })
        .collect();
    let table_renames: Vec<_> = likely_table_renames(&source.catalog, &changes, &target.catalog)
        .into_iter()
        .map(|(from, to, statement)| json!({ "from": from, "to": to, "statement": statement }))
        .collect();
    let lost = changes
        .iter()
        .filter(|c| c.effect == Effect::LosesData)
        .count();
    pretty(&json!({
        "losesData": lost,
        "changes": changes,
        "possibleRenames": renames,
        "possibleTableRenames": table_renames,
        // Drops stay comments: a person decides on them.
        "deployScript": deploy_script(&source.catalog, &target.catalog, &changes, false),
        "keysNotScripted": unscripted_keys(&source.catalog),
        "notReadFromSource": source.skipped,
        "notReadFromTarget": target.skipped,
    }))
}

/// `fabric_schema_dependencies`
pub async fn handle_schema_dependencies(
    sql: Option<String>,
    object: Option<String>,
    sample: bool,
) -> Result<String, String> {
    let parsed = parse_script(&pick(sql, sample, "sql", samples::DEV)?);
    let (mut found, incomplete) = dependencies(&parsed.catalog);
    if let Some(object) = object.filter(|name| !name.trim().is_empty()) {
        let object = object.trim();
        found.retain(|d| d.from.eq_ignore_ascii_case(object) || d.to.eq_ignore_ascii_case(object));
    }
    pretty(&json!({
        "basis": "Parsed from the SQL text. Dynamic SQL is not seen.",
        "dependencies": found,
        "notReadInFull": incomplete,
        "notRead": parsed.skipped,
    }))
}

/// `fabric_schema_migration_check`
pub async fn handle_schema_migration_check(
    sql: Option<String>,
    sample: bool,
) -> Result<String, String> {
    let m = analyze(&pick(sql, sample, "sql", samples::SQL_SERVER)?, &lint);
    let (fix, check, done) = m.counts();
    pretty(&json!({
        "fix": fix,
        "check": check,
        "done": done,
        "findings": m
            .findings
            .iter()
            .map(|f| json!({
                "level": f.level,
                "object": f.object,
                "part": f.part,
                "from": f.from,
                "to": f.to,
                "note": f.issue.message(),
            }))
            .collect::<Vec<_>>(),
        "warehouseScript": m.script(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_sample_answers_and_empty_text_does_not() {
        assert!(
            handle_schema_compare(None, None, true)
                .await
                .unwrap()
                .contains("losesData")
        );
        assert!(handle_schema_migration_check(None, true).await.is_ok());
        assert!(
            handle_schema_dependencies(Some(" ".into()), None, false)
                .await
                .is_err()
        );
    }
}
