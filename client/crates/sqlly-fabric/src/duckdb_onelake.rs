//! Zero-CU local DuckDB queries over Microsoft Fabric OneLake Delta tables and
//! `Files/` paths.
//!
//! DuckDB can read OneLake directly over the ADLS Gen2 `abfss://` protocol
//! using its `azure`, `httpfs`, and `delta` extensions. Because execution
//! happens locally in DuckDB against OneLake storage, these queries consume
//! **0 Fabric Capacity Units (CUs)**.
//!
//! Saved or copied scripts never embed real Entra ID access tokens: they emit
//! either a `CREDENTIAL_CHAIN` secret or a clearly marked `<ONELAKE_ACCESS_TOKEN>`
//! placeholder scoped to `https://storage.azure.com/.default`.

use serde::{Deserialize, Serialize};

use crate::model::ResourceKey;
use crate::onelake::{ONELAKE_DFS_HOST, STORAGE_SCOPE};

/// File format for OneLake `Files/` DuckDB queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OneLakeFileFormat {
    Parquet,
    Csv,
    Json,
    /// Infer the DuckDB reader function from the file extension (falls back to
    /// `read_parquet` when no known extension is present).
    Auto,
}

impl OneLakeFileFormat {
    /// Returns the DuckDB table function name for this format given a path.
    pub fn duckdb_reader(self, relative_path: &str) -> &'static str {
        match self {
            Self::Parquet => "read_parquet",
            Self::Csv => "read_csv_auto",
            Self::Json => "read_json_auto",
            Self::Auto => infer_reader_from_path(relative_path),
        }
    }
}

fn infer_reader_from_path(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".csv") || lower.ends_with(".tsv") || lower.ends_with(".csv.gz") {
        "read_csv_auto"
    } else if lower.ends_with(".json")
        || lower.ends_with(".jsonl")
        || lower.ends_with(".ndjson")
        || lower.ends_with(".json.gz")
    {
        "read_json_auto"
    } else {
        "read_parquet"
    }
}

/// A OneLake target that can be queried locally with DuckDB.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OneLakeTarget {
    /// A Delta Lake table under `Tables/{table}` or `Tables/{schema}/{table}`.
    DeltaTable {
        workspace_id: String,
        lakehouse_id: String,
        schema: Option<String>,
        table: String,
    },
    /// A file, folder, or glob pattern under `Files/{relative_path}`.
    FilesFolder {
        workspace_id: String,
        lakehouse_id: String,
        relative_path: String,
        format: OneLakeFileFormat,
    },
}

impl OneLakeTarget {
    /// Returns the [`ResourceKey`] identifying the workspace and lakehouse.
    pub fn resource_key(&self) -> ResourceKey {
        match self {
            Self::DeltaTable {
                workspace_id,
                lakehouse_id,
                ..
            }
            | Self::FilesFolder {
                workspace_id,
                lakehouse_id,
                ..
            } => ResourceKey {
                workspace_id: workspace_id.clone(),
                item_id: lakehouse_id.clone(),
            },
        }
    }
}

/// Generated DuckDB query specification for a OneLake target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuckDbQuerySpec {
    /// Full runnable DuckDB script (extension setup, secret setup, and SELECT).
    pub sql: String,
    /// The `SELECT ...` statement alone (without extension/secret preamble).
    pub select_sql: String,
    /// Validated `abfss://` URI targeting OneLake.
    pub abfss_uri: String,
    /// DuckDB extensions required to execute `sql` (e.g. `delta`, `azure`, `httpfs`).
    pub required_extensions: Vec<String>,
    /// Secret setup SQL snippet (never contains a real access token).
    pub auth_setup_sql: String,
    /// Human-readable summary noting that 0 Fabric CUs are consumed.
    pub summary: String,
}

/// Validates a OneLake workspace ID, lakehouse ID, schema, or table identifier.
///
/// Rejects empty values, path traversal (`..`, `.`), path separators (`/`, `\`),
/// control characters, URL delimiters (`?`, `#`, `@`), and SQL injection tokens
/// (`'`, `;`, `--`, `/*`, `*/`).
fn validate_identifier(label: &str, value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if trimmed != value {
        return Err(format!(
            "{label} must not have leading or trailing whitespace"
        ));
    }
    if value == "." || value == ".." {
        return Err(format!("{label} must not be a relative path segment"));
    }
    if value.contains("..") {
        return Err(format!("{label} contains disallowed path traversal ('..')"));
    }
    if value.contains('/') || value.contains('\\') {
        return Err(format!("{label} must not contain path separators"));
    }
    if let Some(ch) = value.chars().find(|c| {
        c.is_control()
            || matches!(
                c,
                '\'' | '"' | ';' | '@' | '?' | '#' | '%' | '<' | '>' | '|' | '*' | ':'
            )
    }) {
        return Err(format!("{label} contains disallowed character {:?}", ch));
    }
    if value.contains("--") || value.contains("/*") || value.contains("*/") {
        return Err(format!("{label} contains disallowed SQL comment sequence"));
    }
    Ok(())
}

/// Validates a OneLake `Files/` relative path (allowing `/` segments and `*`
/// globs such as `raw/2026/*.parquet` or `events/**/*.json`).
///
/// Rejects absolute paths, Windows drive letters, backslashes, `.` / `..`
/// traversal segments, control characters, URL query/fragment delimiters, and
/// SQL string/statement injection tokens (`'`, `;`, `--`, `/*`, `*/`).
fn validate_files_relative_path(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Err("relative_path must not be empty".to_string());
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return Err("relative_path must be relative (must not start with '/')".to_string());
    }
    if path.contains('\\') {
        return Err("relative_path must use '/' separators, not '\\'".to_string());
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err("relative_path must not contain a drive prefix".to_string());
    }
    if let Some(ch) = path.chars().find(|c| {
        c.is_control()
            || matches!(
                c,
                '\'' | '"' | ';' | '?' | '#' | '@' | '<' | '>' | '|' | ':'
            )
    }) {
        return Err(format!(
            "relative_path contains disallowed character {:?}",
            ch
        ));
    }
    if path.contains("--") {
        return Err("relative_path contains disallowed SQL comment sequence".to_string());
    }

    let mut normalized_segments = Vec::new();
    for seg in path.split('/') {
        if seg.is_empty() {
            return Err("relative_path must not contain empty path segments".to_string());
        }
        if seg == "." || seg == ".." || seg.contains("..") {
            return Err("relative_path contains disallowed path traversal ('..')".to_string());
        }
        normalized_segments.push(encode_uri_segment_preserving_glob(seg));
    }
    Ok(normalized_segments.join("/"))
}

/// Percent-encodes characters that are not unreserved URI path characters,
/// while preserving `*` so DuckDB glob expressions remain valid.
fn encode_uri_segment_preserving_glob(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'*');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Builds a validated `abfss://` URI for a OneLake Delta table or `Files/` path.
///
/// Format:
/// - Delta (no schema): `abfss://{workspace_id}@onelake.dfs.fabric.microsoft.com/{lakehouse_id}/Tables/{table}`
/// - Delta (with schema): `abfss://{workspace_id}@onelake.dfs.fabric.microsoft.com/{lakehouse_id}/Tables/{schema}/{table}`
/// - Files: `abfss://{workspace_id}@onelake.dfs.fabric.microsoft.com/{lakehouse_id}/Files/{relative_path}`
pub fn build_onelake_abfss_uri(target: &OneLakeTarget) -> Result<String, String> {
    match target {
        OneLakeTarget::DeltaTable {
            workspace_id,
            lakehouse_id,
            schema,
            table,
        } => {
            validate_identifier("workspace_id", workspace_id)?;
            validate_identifier("lakehouse_id", lakehouse_id)?;
            if let Some(s) = schema.as_deref() {
                validate_identifier("schema", s)?;
            }
            validate_identifier("table", table)?;

            let ws = encode_uri_segment_preserving_glob(workspace_id);
            let lh = encode_uri_segment_preserving_glob(lakehouse_id);
            let tbl = encode_uri_segment_preserving_glob(table);
            match schema.as_deref() {
                Some(s) => {
                    let sch = encode_uri_segment_preserving_glob(s);
                    Ok(format!(
                        "abfss://{ws}@{ONELAKE_DFS_HOST}/{lh}/Tables/{sch}/{tbl}"
                    ))
                }
                None => Ok(format!("abfss://{ws}@{ONELAKE_DFS_HOST}/{lh}/Tables/{tbl}")),
            }
        }
        OneLakeTarget::FilesFolder {
            workspace_id,
            lakehouse_id,
            relative_path,
            ..
        } => {
            validate_identifier("workspace_id", workspace_id)?;
            validate_identifier("lakehouse_id", lakehouse_id)?;
            let clean_path = validate_files_relative_path(relative_path)?;

            let ws = encode_uri_segment_preserving_glob(workspace_id);
            let lh = encode_uri_segment_preserving_glob(lakehouse_id);
            Ok(format!(
                "abfss://{ws}@{ONELAKE_DFS_HOST}/{lh}/Files/{clean_path}"
            ))
        }
    }
}

/// Builds the DuckDB Azure secret setup snippet without embedding real secrets.
fn build_auth_setup_sql(use_credential_chain: bool) -> String {
    if use_credential_chain {
        "CREATE OR REPLACE SECRET onelake_auth (\n\
         \x20   TYPE AZURE,\n\
         \x20   PROVIDER CREDENTIAL_CHAIN,\n\
         \x20   ACCOUNT_NAME 'onelake'\n\
         );"
        .to_string()
    } else {
        format!(
            "-- Provide a short-lived Entra ID token scoped to {STORAGE_SCOPE} at runtime.\n\
             -- Never save real access tokens into scripts or version control.\n\
             CREATE OR REPLACE SECRET onelake_auth (\n\
             \x20   TYPE AZURE,\n\
             \x20   PROVIDER ACCESS_TOKEN,\n\
             \x20   ACCESS_TOKEN '<ONELAKE_ACCESS_TOKEN>',\n\
             \x20   ACCOUNT_NAME 'onelake'\n\
             );"
        )
    }
}

/// Generates a complete zero-CU local DuckDB query specification for a OneLake
/// Delta table or `Files/` path.
pub fn generate_duckdb_query(
    target: &OneLakeTarget,
    limit: Option<usize>,
    use_credential_chain: bool,
) -> Result<DuckDbQuerySpec, String> {
    let abfss_uri = build_onelake_abfss_uri(target)?;
    let auth_setup_sql = build_auth_setup_sql(use_credential_chain);

    let (required_extensions, reader_fn, target_label) = match target {
        OneLakeTarget::DeltaTable { schema, table, .. } => {
            let label = match schema.as_deref() {
                Some(s) => format!("Delta table `{s}.{table}`"),
                None => format!("Delta table `{table}`"),
            };
            (
                vec![
                    "delta".to_string(),
                    "azure".to_string(),
                    "httpfs".to_string(),
                ],
                "delta_scan",
                label,
            )
        }
        OneLakeTarget::FilesFolder {
            relative_path,
            format,
            ..
        } => {
            let reader = format.duckdb_reader(relative_path);
            (
                vec!["azure".to_string(), "httpfs".to_string()],
                reader,
                format!("OneLake path `Files/{relative_path}`"),
            )
        }
    };

    let limit_clause = match limit {
        Some(n) => format!("\nLIMIT {n}"),
        None => String::new(),
    };
    let select_sql = format!("SELECT *\nFROM {reader_fn}('{abfss_uri}'){limit_clause};");

    let mut extension_lines = String::new();
    for ext in &required_extensions {
        extension_lines.push_str(&format!("INSTALL {ext};\nLOAD {ext};\n"));
    }

    let auth_mode_label = if use_credential_chain {
        "Azure credential chain"
    } else {
        "runtime access token placeholder"
    };
    let summary = format!(
        "Local DuckDB query over {target_label} via {reader_fn} ({auth_mode_label}) — 0 Fabric CUs consumed."
    );

    let sql = format!(
        "-- {summary}\n\
         {extension_lines}\n\
         {auth_setup_sql}\n\n\
         {select_sql}\n"
    );

    Ok(DuckDbQuerySpec {
        sql,
        select_sql,
        abfss_uri,
        required_extensions,
        auth_setup_sql,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "4f1c2a7e-9b3d-4e6a-8c21-5d7f0b9a3e14";
    const LH: &str = "1a2b3c4d-0003-4a1b-8c2d-3e4f5a6b7c03";

    #[test]
    fn delta_table_without_schema_generates_zero_cu_query() {
        let target = OneLakeTarget::DeltaTable {
            workspace_id: WS.into(),
            lakehouse_id: LH.into(),
            schema: None,
            table: "fact_orders".into(),
        };
        let spec = generate_duckdb_query(&target, Some(100), false).unwrap();
        assert_eq!(
            spec.abfss_uri,
            format!("abfss://{WS}@onelake.dfs.fabric.microsoft.com/{LH}/Tables/fact_orders")
        );
        assert_eq!(spec.required_extensions, vec!["delta", "azure", "httpfs"]);
        assert!(spec.sql.contains("INSTALL delta;\nLOAD delta;"));
        assert!(spec.sql.contains("PROVIDER ACCESS_TOKEN"));
        assert!(spec.sql.contains("<ONELAKE_ACCESS_TOKEN>"));
        assert!(spec.select_sql.contains("delta_scan('abfss://"));
        assert!(spec.select_sql.contains("LIMIT 100;"));
        assert!(spec.summary.contains("0 Fabric CUs consumed"));
    }

    #[test]
    fn delta_table_with_schema_includes_schema_segment() {
        let target = OneLakeTarget::DeltaTable {
            workspace_id: WS.into(),
            lakehouse_id: LH.into(),
            schema: Some("sales".into()),
            table: "orders".into(),
        };
        let spec = generate_duckdb_query(&target, None, true).unwrap();
        assert_eq!(
            spec.abfss_uri,
            format!("abfss://{WS}@onelake.dfs.fabric.microsoft.com/{LH}/Tables/sales/orders")
        );
        assert!(spec.auth_setup_sql.contains("PROVIDER CREDENTIAL_CHAIN"));
        assert!(!spec.select_sql.contains("LIMIT"));
        assert!(spec.summary.contains("sales.orders"));
        assert!(spec.summary.contains("0 Fabric CUs consumed"));
    }

    #[test]
    fn files_folder_supports_parquet_csv_json_and_auto_globs() {
        let pq = OneLakeTarget::FilesFolder {
            workspace_id: WS.into(),
            lakehouse_id: LH.into(),
            relative_path: "raw/2026/*.parquet".into(),
            format: OneLakeFileFormat::Parquet,
        };
        let pq_spec = generate_duckdb_query(&pq, Some(50), true).unwrap();
        assert_eq!(pq_spec.required_extensions, vec!["azure", "httpfs"]);
        assert!(pq_spec.abfss_uri.ends_with("/Files/raw/2026/*.parquet"));
        assert!(pq_spec.select_sql.contains("read_parquet('abfss://"));

        let csv = OneLakeTarget::FilesFolder {
            workspace_id: WS.into(),
            lakehouse_id: LH.into(),
            relative_path: "landing/customers.csv".into(),
            format: OneLakeFileFormat::Auto,
        };
        let csv_spec = generate_duckdb_query(&csv, Some(25), false).unwrap();
        assert!(csv_spec.select_sql.contains("read_csv_auto('abfss://"));

        let json = OneLakeTarget::FilesFolder {
            workspace_id: WS.into(),
            lakehouse_id: LH.into(),
            relative_path: "events/**/*.ndjson".into(),
            format: OneLakeFileFormat::Auto,
        };
        let json_spec = generate_duckdb_query(&json, None, true).unwrap();
        assert!(json_spec.abfss_uri.ends_with("/Files/events/**/*.ndjson"));
        assert!(json_spec.select_sql.contains("read_json_auto('abfss://"));

        let explicit_json = OneLakeTarget::FilesFolder {
            workspace_id: WS.into(),
            lakehouse_id: LH.into(),
            relative_path: "feeds/payload".into(),
            format: OneLakeFileFormat::Json,
        };
        let ej_spec = generate_duckdb_query(&explicit_json, Some(10), true).unwrap();
        assert!(ej_spec.select_sql.contains("read_json_auto('abfss://"));
    }

    #[test]
    fn encodes_spaces_in_names_and_paths() {
        let target = OneLakeTarget::FilesFolder {
            workspace_id: WS.into(),
            lakehouse_id: LH.into(),
            relative_path: "raw data/sales report.parquet".into(),
            format: OneLakeFileFormat::Parquet,
        };
        let uri = build_onelake_abfss_uri(&target).unwrap();
        assert!(uri.ends_with("/Files/raw%20data/sales%20report.parquet"));
    }

    #[test]
    fn rejects_path_traversal_and_sql_injection() {
        let bad_cases = [
            OneLakeTarget::DeltaTable {
                workspace_id: WS.into(),
                lakehouse_id: LH.into(),
                schema: None,
                table: "../secrets".into(),
            },
            OneLakeTarget::DeltaTable {
                workspace_id: WS.into(),
                lakehouse_id: LH.into(),
                schema: Some("dbo'; DROP TABLE x; --".into()),
                table: "orders".into(),
            },
            OneLakeTarget::DeltaTable {
                workspace_id: "".into(),
                lakehouse_id: LH.into(),
                schema: None,
                table: "orders".into(),
            },
            OneLakeTarget::FilesFolder {
                workspace_id: WS.into(),
                lakehouse_id: LH.into(),
                relative_path: "raw/../../other_item/secret.parquet".into(),
                format: OneLakeFileFormat::Parquet,
            },
            OneLakeTarget::FilesFolder {
                workspace_id: WS.into(),
                lakehouse_id: LH.into(),
                relative_path: "/absolute/path.parquet".into(),
                format: OneLakeFileFormat::Parquet,
            },
            OneLakeTarget::FilesFolder {
                workspace_id: WS.into(),
                lakehouse_id: LH.into(),
                relative_path: "raw\\windows\\path.parquet".into(),
                format: OneLakeFileFormat::Parquet,
            },
            OneLakeTarget::FilesFolder {
                workspace_id: WS.into(),
                lakehouse_id: LH.into(),
                relative_path: "raw/file.parquet'); SELECT 1; --".into(),
                format: OneLakeFileFormat::Parquet,
            },
            OneLakeTarget::FilesFolder {
                workspace_id: WS.into(),
                lakehouse_id: LH.into(),
                relative_path: "raw/./file.parquet".into(),
                format: OneLakeFileFormat::Parquet,
            },
            OneLakeTarget::FilesFolder {
                workspace_id: WS.into(),
                lakehouse_id: LH.into(),
                relative_path: "C:/raw/file.parquet".into(),
                format: OneLakeFileFormat::Parquet,
            },
        ];

        for target in bad_cases {
            assert!(
                generate_duckdb_query(&target, Some(10), true).is_err(),
                "expected rejection for {target:?}"
            );
        }
    }

    #[test]
    fn resource_key_matches_workspace_and_lakehouse() {
        let target = OneLakeTarget::DeltaTable {
            workspace_id: WS.into(),
            lakehouse_id: LH.into(),
            schema: None,
            table: "t".into(),
        };
        assert_eq!(
            target.resource_key(),
            ResourceKey {
                workspace_id: WS.into(),
                item_id: LH.into(),
            }
        );
    }
}
