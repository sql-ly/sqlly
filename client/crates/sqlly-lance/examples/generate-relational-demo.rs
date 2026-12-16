#![forbid(unsafe_code)]

//! Dataset D generator: a synthetic SQLite support database (customers,
//! products, tickets), the source update script, the documented pipeline
//! configuration and a manifest describing the expected Lance output. The
//! rows come from `sqlly-services`' `ingestion::demo_data`, shared by path
//! with the acceptance test so the two can never drift apart.

#[path = "../../sqlly-services/src/ingestion/demo_data.rs"]
#[allow(dead_code)]
mod demo_data;

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

const GENERATOR_ID: &str = "generate-relational-demo";
const OUTPUTS: [&str; 6] = [
    "support.sqlite",
    "update.sql",
    "pipeline.json",
    "column-descriptions.json",
    "manifest.json",
    "lance",
];

struct Arguments {
    output: PathBuf,
    overwrite: bool,
    tickets: usize,
}

#[derive(Serialize)]
struct Manifest {
    schema_version: u32,
    generator: &'static str,
    dataset: &'static str,
    synthetic: bool,
    description: &'static str,
    seed: u64,
    tickets: usize,
    customers: usize,
    products: usize,
    source_database: &'static str,
    source_dialect: &'static str,
    source_query: &'static str,
    allowed_fields: AllowedFields,
    secret_columns: Vec<String>,
    update_script: &'static str,
    expected_output: ExpectedOutput,
}

#[derive(Serialize)]
struct AllowedFields {
    id_column: &'static str,
    text_columns: [&'static str; 2],
    metadata_columns: Vec<&'static str>,
    timestamp_column: &'static str,
    operational_join_fields: Vec<&'static str>,
}

#[derive(Serialize)]
struct ExpectedOutput {
    lance_directory: &'static str,
    table: String,
    columns: Vec<&'static str>,
    rows: &'static str,
    source_ids: Vec<String>,
    after_update: AfterUpdate,
    vectors: &'static str,
}

#[derive(Serialize)]
struct AfterUpdate {
    reprocessed_source_ids: Vec<&'static str>,
    deleted_source_ids: Vec<&'static str>,
    unchanged_source_ids: usize,
    note: &'static str,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(arguments) = parse_arguments(std::env::args().skip(1))? else {
        println!("{}", usage());
        return Ok(());
    };
    prepare_output(&arguments.output, arguments.overwrite)?;
    let manifest = generate(&arguments.output, arguments.tickets)?;
    println!(
        "Generated Dataset D with {} tickets at {}",
        manifest.tickets,
        arguments.output.display()
    );
    println!(
        "Ingest with: sqlly-cli ingest --config {} --write",
        arguments.output.join("pipeline.json").display()
    );
    Ok(())
}

fn generate(output: &Path, tickets: usize) -> Result<Manifest, Box<dyn std::error::Error>> {
    let data = demo_data::generate(tickets);
    let connection = rusqlite::Connection::open(output.join("support.sqlite"))?;
    connection.execute_batch(&demo_data::seed_sql(&data))?;
    drop(connection);
    fs::write(output.join("update.sql"), demo_data::update_sql())?;
    fs::write(
        output.join("pipeline.json"),
        demo_data::pipeline_config_json("support.sqlite", "lance"),
    )?;
    let descriptions: Vec<serde_json::Value> = demo_data::column_descriptions()
        .into_iter()
        .map(|(table, column, data_type, description)| {
            serde_json::json!({
                "table": table,
                "column": column,
                "data_type": data_type,
                "description": description,
            })
        })
        .collect();
    write_json(&output.join("column-descriptions.json"), &descriptions)?;
    let source_ids: Vec<String> = data.tickets.iter().map(|t| t.ticket_id.clone()).collect();
    let manifest = Manifest {
        schema_version: 1,
        generator: GENERATOR_ID,
        dataset: "D",
        synthetic: true,
        description: "Synthetic support tickets with customer and product tables for the relational-to-vector demo. No real customer data; tokens and password hashes are fake placeholders that exist to prove secret-looking columns are excluded.",
        seed: demo_data::DATASET_D_SEED,
        tickets: data.tickets.len(),
        customers: data.customers.len(),
        products: data.products.len(),
        source_database: "support.sqlite",
        source_dialect: "SQLite (the same tables can be recreated on SQL Server or PostgreSQL, but this SQL is not claimed to run there unchanged)",
        source_query: demo_data::SOURCE_QUERY,
        allowed_fields: AllowedFields {
            id_column: "ticket_id",
            text_columns: ["subject", "body"],
            metadata_columns: demo_data::METADATA_COLUMNS.to_vec(),
            timestamp_column: "updated_at",
            operational_join_fields: demo_data::OPERATIONAL_FIELDS.to_vec(),
        },
        secret_columns: demo_data::SECRET_COLUMNS
            .iter()
            .map(|(table, column)| format!("{table}.{column}"))
            .collect(),
        update_script: "update.sql",
        expected_output: ExpectedOutput {
            lance_directory: "lance",
            table: format!("{}__test", demo_data::TABLE),
            columns: demo_data::EXPECTED_CHUNK_COLUMNS.to_vec(),
            rows: "one or more chunks per ticket; chunk counts depend on the configured chunking and are measured by the run report, not predicted here",
            source_ids,
            after_update: AfterUpdate {
                reprocessed_source_ids: demo_data::UPDATED_TICKET_IDS.to_vec(),
                deleted_source_ids: demo_data::DELETED_TICKET_IDS.to_vec(),
                unchanged_source_ids: data.tickets.len()
                    - demo_data::UPDATED_TICKET_IDS.len()
                    - demo_data::DELETED_TICKET_IDS.len(),
                note: "update.sql also changes a customer email, which is not an ingested field, so no ticket is reprocessed for it",
            },
            vectors: "offline fixture provider: deterministic token-hash vectors, artificial and not a semantic-quality benchmark",
        },
    };
    write_json(&output.join("manifest.json"), &manifest)?;
    Ok(manifest)
}

fn parse_arguments(
    arguments: impl IntoIterator<Item = String>,
) -> Result<Option<Arguments>, Box<dyn std::error::Error>> {
    let mut output = None;
    let mut overwrite = false;
    let mut tickets = demo_data::DEFAULT_TICKETS;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--output" => {
                output = Some(PathBuf::from(
                    arguments.next().ok_or("--output needs a directory")?,
                ))
            }
            "--overwrite" => overwrite = true,
            "--tickets" => {
                tickets = arguments
                    .next()
                    .ok_or("--tickets needs a number")?
                    .parse()?;
            }
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument {argument}").into()),
        }
    }
    let output = output.ok_or("--output is required")?;
    if output.as_os_str().is_empty() || output.parent().is_none() {
        return Err("--output must name a non-root disposable directory".into());
    }
    if !(demo_data::MIN_TICKETS..=demo_data::MAX_TICKETS).contains(&tickets) {
        return Err(format!(
            "--tickets must be in {}..={}",
            demo_data::MIN_TICKETS,
            demo_data::MAX_TICKETS
        )
        .into());
    }
    Ok(Some(Arguments {
        output,
        overwrite,
        tickets,
    }))
}

fn usage() -> String {
    format!(
        "Usage: generate-relational-demo --output <new-directory> [--overwrite] [--tickets {}..={}]\nDefault: {} tickets, {} customers, 6 products in support.sqlite.",
        demo_data::MIN_TICKETS,
        demo_data::MAX_TICKETS,
        demo_data::DEFAULT_TICKETS,
        demo_data::CUSTOMERS
    )
}

fn prepare_output(output: &Path, overwrite: bool) -> Result<(), Box<dyn std::error::Error>> {
    if output.exists() {
        let metadata = fs::symlink_metadata(output)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err("--output must be a real directory, not a file or symlink".into());
        }
        if !overwrite {
            return Err("output already exists; choose a new directory or pass --overwrite for a prior relational demo".into());
        }
        let marker = output.join("manifest.json");
        let value: serde_json::Value = serde_json::from_slice(
            &fs::read(&marker)
                .map_err(|_| "--overwrite requires this generator's manifest.json")?,
        )?;
        if value.get("generator").and_then(serde_json::Value::as_str) != Some(GENERATOR_ID) {
            return Err("--overwrite refuses a manifest belonging to another generator".into());
        }
        for name in OUTPUTS {
            let path = output.join(name);
            if path.is_dir() {
                fs::remove_dir_all(path)?;
            } else if path.exists() {
                fs::remove_file(path)?;
            }
        }
    }
    fs::create_dir_all(output)?;
    Ok(())
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    fs::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_sqlite_source_and_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("demo");
        prepare_output(&output, false).unwrap();
        let manifest = generate(&output, 24).unwrap();
        assert_eq!(manifest.tickets, 24);
        let connection = rusqlite::Connection::open(output.join("support.sqlite")).unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM tickets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 24);
        connection
            .execute_batch(&fs::read_to_string(output.join("update.sql")).unwrap())
            .unwrap();
        let after: i64 = connection
            .query_row("SELECT COUNT(*) FROM tickets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after, 23);
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("pipeline.json")).unwrap()).unwrap();
        assert_eq!(config["source"]["connection"]["path"], "support.sqlite");
        assert_eq!(
            config["mapping"]["approved_secret_columns"],
            serde_json::json!([])
        );
    }

    #[test]
    fn generation_is_deterministic() {
        let first = demo_data::seed_sql(&demo_data::generate(40));
        let second = demo_data::seed_sql(&demo_data::generate(40));
        assert_eq!(first, second);
    }

    #[test]
    fn overwrite_requires_the_marker() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("demo");
        fs::create_dir(&output).unwrap();
        assert!(prepare_output(&output, false).is_err());
        assert!(prepare_output(&output, true).is_err());
        fs::write(
            output.join("manifest.json"),
            br#"{"generator":"generate-index-demo"}"#,
        )
        .unwrap();
        assert!(prepare_output(&output, true).is_err());
        fs::write(
            output.join("manifest.json"),
            br#"{"generator":"generate-relational-demo"}"#,
        )
        .unwrap();
        fs::write(output.join("keep.txt"), b"keep").unwrap();
        prepare_output(&output, true).unwrap();
        assert!(!output.join("manifest.json").exists());
        assert!(output.join("keep.txt").exists());
    }
}
