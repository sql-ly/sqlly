//! External tables over files in storage.
//!
//! <https://learn.microsoft.com/kusto/management/external-tables-azure-storage>

use super::with;
use crate::ingest_plan::commands::schema_list;
use crate::ingest_plan::source::Secrets;
use crate::ingest_plan::{ColumnSpec, ScalarType, StorageSource};
use crate::text::{entity, string_literal};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternalKind {
    Files,
    Delta,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalTable {
    pub name: String,
    pub kind: ExternalKind,
    /// May be empty for Delta, which carries its own.
    pub columns: Vec<ColumnSpec>,
    /// `csv`, `parquet` and so on; not used for Delta.
    pub format: String,
    /// A datetime column to split files by day on.
    pub partition_by: String,
    /// Every file starts with a header line.
    pub headers: bool,
    pub extension: String,
    pub folder: String,
    pub location: StorageSource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalIssue {
    MissingName,
    /// Tables and external tables share the rules for names.
    NoColumns,
    MissingFormat,
    PartitionColumnMissing(String),
    PartitionColumnNotDatetime(String),
    /// The table keeps the credential, and stops working when it expires.
    StoresCredential,
}

impl ExternalIssue {
    pub fn is_fatal(&self) -> bool {
        !matches!(self, Self::StoresCredential)
    }
}

impl ExternalTable {
    pub fn issues(&self) -> Vec<ExternalIssue> {
        let mut out = Vec::new();
        if self.name.trim().is_empty() {
            out.push(ExternalIssue::MissingName);
        }
        if self.kind == ExternalKind::Files {
            if self.columns.is_empty() {
                out.push(ExternalIssue::NoColumns);
            }
            if self.format.trim().is_empty() {
                out.push(ExternalIssue::MissingFormat);
            }
            let partition = self.partition_by.trim();
            if !partition.is_empty() {
                match self.columns.iter().find(|c| c.name == partition) {
                    None => {
                        out.push(ExternalIssue::PartitionColumnMissing(partition.into()));
                    }
                    Some(column) if column.ty != ScalarType::DateTime => {
                        out.push(ExternalIssue::PartitionColumnNotDatetime(partition.into()));
                    }
                    Some(_) => {}
                }
            }
        }
        if self.location.has_secret() {
            out.push(ExternalIssue::StoresCredential);
        }
        out
    }

    pub fn command(&self, secrets: Secrets) -> String {
        let mut properties = Vec::new();
        if !self.folder.trim().is_empty() {
            properties.push(format!("folder={}", string_literal(self.folder.trim())));
        }
        let mut out = format!(
            ".create-or-alter external table {}",
            entity(self.name.trim())
        );
        match self.kind {
            ExternalKind::Delta => {
                if !self.columns.is_empty() {
                    out.push_str(&format!(" {}", schema_list(&self.columns)));
                }
                out.push_str("\nkind=delta");
            }
            ExternalKind::Files => {
                out.push_str(&format!(" {}\nkind=storage", schema_list(&self.columns)));
                let partition = self.partition_by.trim();
                if !partition.is_empty() {
                    // A name the columns do not use, as the service requires.
                    let mut name = "Date".to_string();
                    while self.columns.iter().any(|c| c.name == name) {
                        name.push('_');
                    }
                    out.push_str(&format!(
                        "\npartition by ({name}:datetime = bin({}, 1d))",
                        entity(partition)
                    ));
                }
                out.push_str(&format!("\ndataformat={}", keyword(&self.format)));
                if self.headers {
                    properties.push("includeHeaders='All'".to_string());
                }
                let extension = self.extension.trim();
                if !extension.is_empty() {
                    properties.push(format!("fileExtension={}", string_literal(extension)));
                }
            }
        }
        out.push_str(&format!("\n(\n    {}\n)", self.location.literal(secrets)));
        if !properties.is_empty() {
            out.push_str(&format!("\n{}", with(&properties).trim_start()));
        }
        out
    }

    /// Show the table's first rows once it exists.
    pub fn sample_query(&self) -> String {
        format!(
            "external_table({})\n| take 50",
            string_literal(self.name.trim())
        )
    }
}

/// A format name is bare in the command, so nothing but letters may pass.
fn keyword(format: &str) -> String {
    format
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_plan::source::AuthKind;

    fn table() -> ExternalTable {
        ExternalTable {
            name: "Ext".into(),
            kind: ExternalKind::Files,
            columns: vec![ColumnSpec {
                name: "Date".into(),
                ty: ScalarType::DateTime,
            }],
            format: "csv".into(),
            partition_by: "Date".into(),
            headers: true,
            extension: ".csv".into(),
            folder: String::new(),
            location: StorageSource::new(
                "https://a.blob.core.windows.net/c",
                AuthKind::AccountKey,
                "",
                "SECRETSECRETSECRET==",
            )
            .unwrap(),
        }
    }

    #[test]
    fn a_partitioned_table_over_files() {
        assert_eq!(table().issues(), [ExternalIssue::StoresCredential]);
        assert_eq!(
            table().command(Secrets::Hidden),
            ".create-or-alter external table ['Ext'] (['Date']:datetime)\nkind=storage\npartition by (Date_:datetime = bin(['Date'], 1d))\ndataformat=csv\n(\n    h'https://a.blob.core.windows.net/c;<account key>'\n)\nwith (includeHeaders='All', fileExtension='.csv')"
        );
        assert!(table().command(Secrets::Sent).contains("SECRETSECRET"));
    }

    #[test]
    fn delta_needs_no_columns_and_mistakes_are_named() {
        let mut delta = table();
        delta.kind = ExternalKind::Delta;
        delta.columns.clear();
        assert_eq!(delta.issues(), [ExternalIssue::StoresCredential]);
        assert!(!delta.command(Secrets::Hidden).contains("dataformat"));
        let mut bad = table();
        bad.partition_by = "gone".into();
        bad.format = "csv\n.drop".into();
        assert_eq!(
            bad.issues()[0],
            ExternalIssue::PartitionColumnMissing("gone".into())
        );
        assert!(
            bad.command(Secrets::Hidden)
                .contains("dataformat=csvdrop\n")
        );
    }
}
