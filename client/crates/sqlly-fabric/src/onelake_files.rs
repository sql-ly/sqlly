//! OneLake `Files/` folder & shortcut explorer with folder size rollups,
//! file-format counts, shortcut health checks, and ready-to-run zero-CU DuckDB
//! SQL snippets.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};
use crate::onelake::ONELAKE_DFS_HOST;

/// A file or directory entry discovered under a Lakehouse's `Files/` area.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneLakeFileEntry {
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub last_modified: Option<DateTime<Utc>>,
    pub content_type: Option<String>,
    pub shortcut_target: Option<String>,
}

/// Supported OneLake shortcut storage targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShortcutTargetType {
    OneLake,
    Adls,
    S3,
    Gcs,
    Dataverse,
}

impl ShortcutTargetType {
    pub fn label(self) -> &'static str {
        match self {
            Self::OneLake => "OneLake",
            Self::Adls => "ADLS Gen2",
            Self::S3 => "Amazon S3",
            Self::Gcs => "Google Cloud Storage",
            Self::Dataverse => "Dataverse",
        }
    }
}

/// Health status of a OneLake shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShortcutHealthStatus {
    Healthy,
    BrokenTarget,
    AuthExpired,
    CrossEnvLeak,
}

impl ShortcutHealthStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Healthy => "Healthy",
            Self::BrokenTarget => "Broken Target",
            Self::AuthExpired => "Auth Expired",
            Self::CrossEnvLeak => "Cross-Env Leak",
        }
    }
}

/// Health check result for a single OneLake shortcut under `Files/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneLakeShortcutCheck {
    pub name: String,
    pub path: String,
    pub target_type: ShortcutTargetType,
    pub target_uri: String,
    pub status: ShortcutHealthStatus,
    pub detail: String,
}

/// Aggregated size and format metrics for a single folder under `Files/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderRollup {
    pub folder_path: String,
    pub file_count: usize,
    pub total_size_bytes: u64,
    pub parquet_count: usize,
    pub csv_count: usize,
    pub json_count: usize,
    pub other_count: usize,
    /// Zero-CU DuckDB SQL snippet for the dominant queryable format in this folder.
    pub duckdb_sql: Option<String>,
}

/// Zero-CU DuckDB SQL snippet for an individual queryable file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileQuerySnippet {
    pub path: String,
    pub format: String,
    pub duckdb_sql: String,
}

/// Complete OneLake `Files/` explorer report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneLakeFilesReport {
    pub workspace: String,
    pub lakehouse: String,
    pub total_files: usize,
    pub total_dirs: usize,
    pub total_size_bytes: u64,
    pub parquet_files: usize,
    pub csv_files: usize,
    pub json_files: usize,
    pub other_files: usize,
    pub folder_rollups: Vec<FolderRollup>,
    pub shortcut_checks: Vec<OneLakeShortcutCheck>,
    pub unhealthy_shortcut_count: usize,
    pub cross_env_leak_count: usize,
    pub file_snippets: Vec<FileQuerySnippet>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    Parquet,
    Csv,
    Json,
    Other,
}

fn classify_file(path: &str, content_type: Option<&str>) -> FileKind {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".parquet") || lower.ends_with(".parq") {
        return FileKind::Parquet;
    }
    if lower.ends_with(".csv") || lower.ends_with(".tsv") || lower.ends_with(".csv.gz") {
        return FileKind::Csv;
    }
    if lower.ends_with(".json")
        || lower.ends_with(".jsonl")
        || lower.ends_with(".ndjson")
        || lower.ends_with(".json.gz")
    {
        return FileKind::Json;
    }
    if let Some(ct) = content_type {
        let ct_lower = ct.to_ascii_lowercase();
        if ct_lower.contains("parquet") {
            return FileKind::Parquet;
        }
        if ct_lower.contains("csv") {
            return FileKind::Csv;
        }
        if ct_lower.contains("json") {
            return FileKind::Json;
        }
    }
    FileKind::Other
}

fn normalize_files_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('/').trim_end_matches('/');
    if let Some(stripped) = trimmed
        .strip_prefix("Files/")
        .or_else(|| trimmed.strip_prefix("files/"))
    {
        format!("Files/{stripped}")
    } else if trimmed.eq_ignore_ascii_case("Files") || trimmed.is_empty() {
        "Files".to_string()
    } else {
        format!("Files/{trimmed}")
    }
}

fn parent_folder(normalized_path: &str) -> String {
    match normalized_path.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => parent.to_string(),
        _ => "Files".to_string(),
    }
}

fn escape_sql_single_quoted(s: &str) -> String {
    s.replace('\'', "''")
}

fn abfss_uri(workspace: &str, lakehouse: &str, normalized_path: &str) -> String {
    let lh_segment = if lakehouse.ends_with(".Lakehouse") {
        lakehouse.to_string()
    } else {
        format!("{lakehouse}.Lakehouse")
    };
    format!("abfss://{workspace}@{ONELAKE_DFS_HOST}/{lh_segment}/{normalized_path}")
}

fn build_duckdb_snippet(reader: &str, uri: &str) -> String {
    let escaped = escape_sql_single_quoted(uri);
    format!("SELECT * FROM {reader}('{escaped}') LIMIT 100;")
}

/// Analyze OneLake `Files/` entries and shortcut checks into folder rollups,
/// format counts, shortcut diagnostics, and zero-CU DuckDB SQL snippets.
pub fn analyze_onelake_files(
    workspace: &str,
    lakehouse: &str,
    entries: &[OneLakeFileEntry],
    shortcuts: &[OneLakeShortcutCheck],
) -> OneLakeFilesReport {
    let mut total_files = 0_usize;
    let mut total_dirs = 0_usize;
    let mut total_size_bytes = 0_u64;
    let mut parquet_files = 0_usize;
    let mut csv_files = 0_usize;
    let mut json_files = 0_usize;
    let mut other_files = 0_usize;

    let mut folders: BTreeMap<String, FolderRollup> = BTreeMap::new();
    let mut file_snippets = Vec::new();

    for entry in entries {
        let norm = normalize_files_path(&entry.path);
        if entry.is_dir {
            total_dirs += 1;
            folders.entry(norm.clone()).or_insert_with(|| FolderRollup {
                folder_path: norm,
                file_count: 0,
                total_size_bytes: 0,
                parquet_count: 0,
                csv_count: 0,
                json_count: 0,
                other_count: 0,
                duckdb_sql: None,
            });
            continue;
        }

        total_files += 1;
        total_size_bytes = total_size_bytes.saturating_add(entry.size_bytes);
        let kind = classify_file(&norm, entry.content_type.as_deref());
        match kind {
            FileKind::Parquet => parquet_files += 1,
            FileKind::Csv => csv_files += 1,
            FileKind::Json => json_files += 1,
            FileKind::Other => other_files += 1,
        }

        let folder_key = parent_folder(&norm);
        let rollup = folders
            .entry(folder_key.clone())
            .or_insert_with(|| FolderRollup {
                folder_path: folder_key,
                file_count: 0,
                total_size_bytes: 0,
                parquet_count: 0,
                csv_count: 0,
                json_count: 0,
                other_count: 0,
                duckdb_sql: None,
            });
        rollup.file_count += 1;
        rollup.total_size_bytes = rollup.total_size_bytes.saturating_add(entry.size_bytes);
        match kind {
            FileKind::Parquet => rollup.parquet_count += 1,
            FileKind::Csv => rollup.csv_count += 1,
            FileKind::Json => rollup.json_count += 1,
            FileKind::Other => rollup.other_count += 1,
        }

        let snippet_spec = match kind {
            FileKind::Parquet => Some(("Parquet", "read_parquet")),
            FileKind::Csv => Some(("CSV", "read_csv_auto")),
            FileKind::Json => Some(("JSON", "read_json_auto")),
            FileKind::Other => None,
        };
        if let Some((fmt, reader)) = snippet_spec {
            let uri = abfss_uri(workspace, lakehouse, &norm);
            file_snippets.push(FileQuerySnippet {
                path: norm,
                format: fmt.to_string(),
                duckdb_sql: build_duckdb_snippet(reader, &uri),
            });
        }
    }

    let mut folder_rollups: Vec<FolderRollup> = folders
        .into_values()
        .map(|mut rollup| {
            let dominant = if rollup.parquet_count > 0 {
                Some(("read_parquet", "*.parquet"))
            } else if rollup.csv_count > 0 {
                Some(("read_csv_auto", "*.csv"))
            } else if rollup.json_count > 0 {
                Some(("read_json_auto", "*.json"))
            } else {
                None
            };
            if let Some((reader, glob)) = dominant {
                let glob_path = format!("{}/{glob}", rollup.folder_path);
                let uri = abfss_uri(workspace, lakehouse, &glob_path);
                rollup.duckdb_sql = Some(build_duckdb_snippet(reader, &uri));
            }
            rollup
        })
        .collect();
    folder_rollups.sort_by(|a, b| {
        b.total_size_bytes
            .cmp(&a.total_size_bytes)
            .then_with(|| a.folder_path.cmp(&b.folder_path))
    });

    let unhealthy_shortcut_count = shortcuts
        .iter()
        .filter(|s| s.status != ShortcutHealthStatus::Healthy)
        .count();
    let cross_env_leak_count = shortcuts
        .iter()
        .filter(|s| s.status == ShortcutHealthStatus::CrossEnvLeak)
        .count();

    OneLakeFilesReport {
        workspace: workspace.to_string(),
        lakehouse: lakehouse.to_string(),
        total_files,
        total_dirs,
        total_size_bytes,
        parquet_files,
        csv_files,
        json_files,
        other_files,
        folder_rollups,
        shortcut_checks: shortcuts.to_vec(),
        unhealthy_shortcut_count,
        cross_env_leak_count,
        file_snippets,
    }
}

impl OneLakeFilesReport {
    /// Render a Markdown summary of folder rollups, shortcut health, and DuckDB snippets.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# OneLake Files Explorer — {} / {}\n\n",
            md_cell(&self.workspace),
            md_cell(&self.lakehouse)
        ));
        out.push_str(&format!(
            "- **Files:** {} ({} dirs) | **Total Size:** {} bytes\n",
            self.total_files, self.total_dirs, self.total_size_bytes
        ));
        out.push_str(&format!(
            "- **Formats:** Parquet {} | CSV {} | JSON {} | Other {}\n",
            self.parquet_files, self.csv_files, self.json_files, self.other_files
        ));
        out.push_str(&format!(
            "- **Shortcuts:** {} total | {} unhealthy | {} cross-env leak(s)\n\n",
            self.shortcut_checks.len(),
            self.unhealthy_shortcut_count,
            self.cross_env_leak_count
        ));

        if !self.folder_rollups.is_empty() {
            out.push_str("## Folder Rollups\n\n");
            out.push_str(
                "| Folder | Files | Size (bytes) | Parquet | CSV | JSON | Zero-CU DuckDB SQL |\n",
            );
            out.push_str("| --- | ---: | ---: | ---: | ---: | ---: | --- |\n");
            for f in &self.folder_rollups {
                let sql = f.duckdb_sql.as_deref().unwrap_or("—");
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | `{}` |\n",
                    md_cell(&f.folder_path),
                    f.file_count,
                    f.total_size_bytes,
                    f.parquet_count,
                    f.csv_count,
                    f.json_count,
                    md_cell(sql)
                ));
            }
            out.push('\n');
        }

        if !self.shortcut_checks.is_empty() {
            out.push_str("## Shortcut Health\n\n");
            out.push_str("| Name | Path | Target Type | Status | Detail |\n");
            out.push_str("| --- | --- | --- | --- | --- |\n");
            for s in &self.shortcut_checks {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} |\n",
                    md_cell(&s.name),
                    md_cell(&s.path),
                    s.target_type.label(),
                    s.status.label(),
                    md_cell(&s.detail)
                ));
            }
            out.push('\n');
        }

        out
    }

    /// Render folder rollups as RFC 4180 CSV.
    pub fn to_csv(&self) -> String {
        let mut out = String::from(
            "workspace,lakehouse,folder_path,file_count,total_size_bytes,parquet_count,csv_count,json_count,other_count,duckdb_sql\r\n",
        );
        for f in &self.folder_rollups {
            let cols = [
                csv_field(&self.workspace),
                csv_field(&self.lakehouse),
                csv_field(&f.folder_path),
                f.file_count.to_string(),
                f.total_size_bytes.to_string(),
                f.parquet_count.to_string(),
                f.csv_count.to_string(),
                f.json_count.to_string(),
                f.other_count.to_string(),
                csv_field(f.duckdb_sql.as_deref().unwrap_or("")),
            ];
            out.push_str(&cols.join(","));
            out.push_str("\r\n");
        }
        out
    }

    /// Render the full report as pretty-printed JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolls_up_folders_counts_formats_and_builds_zero_cu_duckdb_snippets() {
        let entries = vec![
            OneLakeFileEntry {
                path: "Files/landing/orders".into(),
                is_dir: true,
                size_bytes: 0,
                last_modified: None,
                content_type: None,
                shortcut_target: None,
            },
            OneLakeFileEntry {
                path: "Files/landing/orders/2026-06-01.parquet".into(),
                is_dir: false,
                size_bytes: 1_048_576,
                last_modified: None,
                content_type: Some("application/octet-stream".into()),
                shortcut_target: None,
            },
            OneLakeFileEntry {
                path: "landing/orders/2026-06-02.parquet".into(),
                is_dir: false,
                size_bytes: 2_097_152,
                last_modified: None,
                content_type: None,
                shortcut_target: None,
            },
            OneLakeFileEntry {
                path: "Files/raw/customers.csv".into(),
                is_dir: false,
                size_bytes: 4096,
                last_modified: None,
                content_type: Some("text/csv".into()),
                shortcut_target: None,
            },
            OneLakeFileEntry {
                path: "Files/events/clickstream.jsonl".into(),
                is_dir: false,
                size_bytes: 8192,
                last_modified: None,
                content_type: Some("application/json".into()),
                shortcut_target: None,
            },
        ];

        let shortcuts = vec![
            OneLakeShortcutCheck {
                name: "ext_s3_archive".into(),
                path: "Files/archive".into(),
                target_type: ShortcutTargetType::S3,
                target_uri: "s3://corp-archive/events".into(),
                status: ShortcutHealthStatus::Healthy,
                detail: "Target reachable".into(),
            },
            OneLakeShortcutCheck {
                name: "dev_leak".into(),
                path: "Files/ref_data".into(),
                target_type: ShortcutTargetType::OneLake,
                target_uri:
                    "abfss://ws-dev@onelake.dfs.fabric.microsoft.com/lh_dev.Lakehouse/Files/ref"
                        .into(),
                status: ShortcutHealthStatus::CrossEnvLeak,
                detail: "Prod lakehouse shortcut points to Dev workspace".into(),
            },
        ];

        let report = analyze_onelake_files("ws-prod", "lh_bronze", &entries, &shortcuts);
        assert_eq!(report.total_files, 4);
        assert_eq!(report.total_dirs, 1);
        assert_eq!(report.parquet_files, 2);
        assert_eq!(report.csv_files, 1);
        assert_eq!(report.json_files, 1);
        assert_eq!(report.unhealthy_shortcut_count, 1);
        assert_eq!(report.cross_env_leak_count, 1);
        assert_eq!(report.folder_rollups[0].folder_path, "Files/landing/orders");
        assert!(
            report.folder_rollups[0]
                .duckdb_sql
                .as_deref()
                .unwrap()
                .contains("read_parquet('abfss://ws-prod@onelake.dfs.fabric.microsoft.com/lh_bronze.Lakehouse/Files/landing/orders/*.parquet')")
        );
        assert_eq!(report.file_snippets.len(), 4);

        let md = report.to_markdown().replace("\r\n", "\n");
        assert!(md.contains("Files/landing/orders"));
        assert!(md.contains("Cross-Env Leak"));

        let csv = report.to_csv().replace("\r\n", "\n");
        assert!(csv.contains("read_csv_auto"));

        let json: serde_json::Value = serde_json::from_str(&report.to_json()).unwrap();
        assert_eq!(json["cross_env_leak_count"], 1);
    }
}
