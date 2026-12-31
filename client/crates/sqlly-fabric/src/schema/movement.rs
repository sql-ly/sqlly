//! Statements that move data in and out: `COPY INTO`, `CREATE TABLE AS
//! SELECT`, and export to a file.
//!
//! <https://learn.microsoft.com/sql/t-sql/statements/copy-into-transact-sql?view=fabric>
//!
//! No page documents a statement that writes files from a warehouse
//! (`CREATE EXTERNAL TABLE AS SELECT` is not for Fabric), so the export reads
//! the table's Delta files from OneLake with DuckDB.

use serde::{Deserialize, Serialize};

use crate::ResourceKey;
use crate::duckdb_onelake::{OneLakeTarget, generate_duckdb_query};

use super::catalog::Table;
use super::script::column_list;
use super::token::{literal, quote, quote_pair};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FileType {
    #[default]
    Parquet,
    Csv,
    JsonLines,
}

impl FileType {
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Parquet => "PARQUET",
            Self::Csv => "CSV",
            Self::JsonLines => "JSONL",
        }
    }

    pub fn from_address(address: &str) -> Option<Self> {
        let path = address.split(['?', '#']).next()?.to_ascii_lowercase();
        let path = path.strip_suffix(".gz").unwrap_or(&path);
        if path.ends_with(".parquet") {
            Some(Self::Parquet)
        } else if path.ends_with(".csv") || path.ends_with(".txt") || path.ends_with(".tsv") {
            Some(Self::Csv)
        } else if path.ends_with(".jsonl") || path.ends_with(".ndjson") {
            Some(Self::JsonLines)
        } else {
            None
        }
    }
}

/// Why a file address cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AddressProblem {
    Empty,
    NotHttps,
    /// Not Azure Storage or OneLake.
    UnknownHost,
    /// A shared access signature is in the address; it is a secret and
    /// belongs in `CREDENTIAL`.
    HasSignature,
}

/// Checks an address against the documented forms:
/// `https://<account>.blob|dfs.core.windows.net/…` and
/// `https://onelake.dfs.fabric.microsoft.com/…`.
pub fn check_address(address: &str) -> Result<(), AddressProblem> {
    let address = address.trim();
    if address.is_empty() {
        return Err(AddressProblem::Empty);
    }
    let Some(rest) = address.strip_prefix("https://") else {
        return Err(AddressProblem::NotHttps);
    };
    let host = rest
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let known = host.ends_with(".blob.core.windows.net")
        || host.ends_with(".dfs.core.windows.net")
        || host == "onelake.dfs.fabric.microsoft.com"
        || host == "onelake.blob.fabric.microsoft.com";
    if !known {
        return Err(AddressProblem::UnknownHost);
    }
    if address.contains('?') {
        return Err(AddressProblem::HasSignature);
    }
    Ok(())
}

/// `COPY INTO` with your own Microsoft Entra sign-in, the default. Options
/// follow the file type: a header row for CSV, no error limit for Parquet.
pub fn copy_into(table: &Table, address: &str, file: FileType) -> Result<String, AddressProblem> {
    check_address(address)?;
    let identity = table.columns.iter().any(|c| c.identity);
    let columns: Vec<String> = table
        .columns
        .iter()
        .filter(|c| !c.identity)
        .map(|c| c.name.clone())
        .collect();
    let mut options = vec![format!("FILE_TYPE = '{}'", file.keyword())];
    let mut notes = vec![
        "-- Reads the files with your Microsoft Entra sign-in. The table must exist.".to_string(),
    ];
    match file {
        FileType::Csv => {
            options.push("FIRSTROW = 2".into());
            let path = address.trim().to_ascii_lowercase();
            let tabs = path.strip_suffix(".gz").unwrap_or(&path).ends_with(".tsv");
            options.push(format!(
                "FIELDTERMINATOR = '{}'",
                if tabs { "0x09" } else { "," }
            ));
            options.push("FIELDQUOTE = '\"'".into());
            // No row terminator: the default takes both line endings, while
            // 0x0A leaves a carriage return in the last column. A file with
            // other columns than the table loads wrong values unless counted;
            // with a column list the counts differ by design.
            if !identity {
                options.push("MATCH_COLUMN_COUNT = 'ON'".into());
            }
            options.push("ENCODING = 'UTF8'".into());
            notes.push("-- CSV columns are read in the order below; the first row is a header.".into());
            if address.to_ascii_lowercase().ends_with(".gz") {
                options.push("COMPRESSION = 'Gzip'".into());
                options.push("PARSER_VERSION = '1.0'".into());
            }
        }
        FileType::Parquet => notes.push(
            "-- Parquet columns are matched by name, letter case included. A name that does not match loads as NULL.".into(),
        ),
        FileType::JsonLines => {}
    }
    // Listing columns by name leaves an identity column to the warehouse.
    let list = if identity {
        format!(" ({})", column_list(&columns))
    } else {
        String::new()
    };
    Ok(format!(
        "{}\nCOPY INTO {}{list}\nFROM {}\nWITH (\n    {}\n);",
        notes.join("\n"),
        quote_pair(&table.schema, &table.name),
        literal(address.trim()),
        options.join(",\n    ")
    ))
}

/// `CREATE TABLE … AS SELECT` of a table, with its clustering.
pub fn create_table_as(table: &Table, new_name: &str) -> String {
    let columns: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    let cluster = if table.cluster_by.is_empty() {
        String::new()
    } else {
        format!("\nWITH (CLUSTER BY ({}))", column_list(&table.cluster_by))
    };
    format!(
        "-- Keys, grants, row-level security and masks are not carried over by CREATE TABLE AS SELECT. An identity column is.\n\
         CREATE TABLE {}{cluster}\nAS\nSELECT {}\nFROM {};",
        quote_pair(&table.schema, new_name),
        column_list(&columns),
        quote_pair(&table.schema, &table.name)
    )
}

/// A DuckDB script that copies the table to a file on this computer. DuckDB
/// reads the Delta files directly, so warehouse security rules such as row
/// filters and masks do not apply to it. The file goes into `folder`.
pub fn export_script(
    item: &ResourceKey,
    table: &Table,
    file: FileType,
    folder: &str,
) -> Result<String, String> {
    let (extension, options) = match file {
        FileType::Parquet => ("parquet", "FORMAT parquet"),
        FileType::Csv => ("csv", "FORMAT csv, HEADER"),
        FileType::JsonLines => ("jsonl", "FORMAT json"),
    };
    let spec = generate_duckdb_query(
        &OneLakeTarget::DeltaTable {
            workspace_id: item.workspace_id.clone(),
            lakehouse_id: item.item_id.clone(),
            schema: Some(table.schema.clone()),
            table: table.name.clone(),
        },
        None,
        true,
    )?;
    let select = spec.select_sql.trim_end().trim_end_matches(';');
    let copy = format!(
        "COPY (\n{select}\n) TO '{}/{}.{extension}' ({options});",
        folder.trim_end_matches(['/', '\\']).replace('\'', "''"),
        super::project::file_word(&table.name).replace('\'', "''")
    );
    if !spec.sql.contains(&spec.select_sql) {
        return Err("the DuckDB script has no query to export".into());
    }
    Ok(spec.sql.replace(&spec.select_sql, &copy))
}

/// A `CAST` for a column whose type the target spells differently.
pub fn cast_column(name: &str, to: &str) -> String {
    format!("CAST({0} AS {to}) AS {0}", quote(name))
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_script;
    use super::*;

    fn table() -> Table {
        parse_script("CREATE TABLE a (Id bigint IDENTITY, x int) WITH (CLUSTER BY (x))")
            .catalog
            .tables
            .remove(0)
    }

    const FILE: &str = "https://acct.blob.core.windows.net/c/a.csv";

    #[test]
    fn addresses_must_be_documented_and_hold_no_secret() {
        assert_eq!(check_address(FILE), Ok(()));
        for (address, problem) in [
            ("", AddressProblem::Empty),
            (
                "abfss://c@a.dfs.core.windows.net/x",
                AddressProblem::NotHttps,
            ),
            ("https://example.com/a.csv", AddressProblem::UnknownHost),
            (
                "https://a.blob.core.windows.net.evil.com/a",
                AddressProblem::UnknownHost,
            ),
            (
                "https://a.blob.core.windows.net/c/a.csv?sig=x",
                AddressProblem::HasSignature,
            ),
        ] {
            assert_eq!(check_address(address), Err(problem), "{address}");
        }
    }

    #[test]
    fn copy_into_leaves_the_identity_column_out() {
        let sql = copy_into(&table(), FILE, FileType::Csv).unwrap();
        assert!(sql.contains("COPY INTO [dbo].[a] ([x])\nFROM 'https://acct"));
        assert!(sql.contains("FIRSTROW = 2") && !sql.contains("MAXERRORS"));
        let sql = copy_into(&table(), FILE, FileType::Parquet).unwrap();
        assert!(!sql.contains("FIRSTROW"));
    }

    #[test]
    fn a_text_file_is_not_loaded_into_the_wrong_columns() {
        let plain = parse_script("CREATE TABLE a (x int, y varchar(9))");
        let plain = &plain.catalog.tables[0];
        let sql = copy_into(plain, FILE, FileType::Csv).unwrap();
        assert!(sql.contains("MATCH_COLUMN_COUNT = 'ON'"), "{sql}");
        assert!(!sql.contains("ROWTERMINATOR"), "{sql}");
        assert!(sql.contains("FIELDTERMINATOR = ','"), "{sql}");
        let tabs = FILE.replace(".csv", ".tsv");
        let sql = copy_into(plain, &tabs, FileType::Csv).unwrap();
        assert!(sql.contains("FIELDTERMINATOR = '0x09'"), "{sql}");
        let sql = copy_into(&table(), FILE, FileType::Csv).unwrap();
        assert!(!sql.contains("MATCH_COLUMN_COUNT"), "{sql}");
    }

    #[test]
    fn a_copied_table_keeps_its_identity_column() {
        let sql = create_table_as(&table(), "b");
        assert!(sql.contains("An identity column is."), "{sql}");
        assert!(sql.contains("row-level security"), "{sql}");
    }

    #[test]
    fn the_file_type_comes_from_the_name() {
        assert_eq!(
            FileType::from_address("https://x/a.CSV.gz"),
            Some(FileType::Csv)
        );
        assert_eq!(
            FileType::from_address("https://x/a.jsonl"),
            Some(FileType::JsonLines)
        );
        assert_eq!(FileType::from_address("https://x/folder/"), None);
    }

    #[test]
    fn the_export_wraps_the_query_in_a_copy() {
        let item = ResourceKey {
            workspace_id: "ws".into(),
            item_id: "wh".into(),
        };
        let sql = export_script(&item, &table(), FileType::Csv, "/tmp/o'x/").unwrap();
        assert!(sql.contains("COPY (\nSELECT *"));
        assert!(sql.contains(") TO '/tmp/o''x/a.csv' (FORMAT csv, HEADER);"));
        assert!(sql.contains("/wh/Tables/dbo/a"));
    }
}
