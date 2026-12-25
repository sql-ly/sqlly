//! Export a pipeline as a config file plus runnable examples. The config
//! format has no credential fields: relational sources point at a saved
//! connection id (credentials stay in the OS store) or a SQLite file.

use serde::{Deserialize, Serialize};

use super::config::{PipelineConfig, SourceConfig};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineExport {
    pub config_file_name: String,
    pub config_json: String,
    /// POSIX shell script: dry run, then a write to the isolated test table.
    pub shell_example: String,
    /// Python that inspects the written table's lineage with LanceDB.
    pub python_example: String,
    pub notes: Vec<String>,
}

pub fn export_pipeline(config: &PipelineConfig) -> PipelineExport {
    let file = format!("{}.pipeline.json", file_stem(&config.name));
    let table = config.target.resolved_table();
    let target = config.target.path.display().to_string();
    let safe_name: String = config
        .name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '"' { '\'' } else { c })
        .collect();
    let py_target = serde_json::to_string(&target).expect("target path serializes as JSON string");
    let py_table = serde_json::to_string(&table).expect("table name serializes as JSON string");
    let shell_example = format!(
        "#!/bin/sh\n# SQLLY ingestion pipeline \"{safe_name}\". No credentials are stored in {file}.\nset -eu\n# 1. Dry run: reads the source read-only and reports what would change.\nsqlly-cli ingest --config {file}\n# 2. Write the isolated target table and run configured indexes.\nsqlly-cli ingest --config {file} --write\n# Add --approve-paid-calls only after reviewing the cost estimate printed by step 1.\n",
    );
    let py_install = sqlly_retrieval::codegen::PYTHON_DEPENDENCY_GUIDANCE;
    let python_example = format!(
        "# Requires: {py_install}  (pin the version you validated)\nimport lancedb\n\ndb = lancedb.connect({py_target})\ntable = db.open_table({py_table})\nprint(table.count_rows(), \"chunks\")\nlineage = table.search().select([\"source_id\", \"chunk_ordinal\", \"content_hash\", \"embedding_model\", \"embedding_revision\", \"pipeline_run_id\"]).limit(10).to_list()\nfor row in lineage:\n    print(row)\n",
    );
    let mut notes = vec![
        "The exported configuration contains no passwords, tokens or keys.".to_owned(),
        "Access rules from the source database are not copied to the Lance table; authorize readers of the destination separately.".to_owned(),
    ];
    if let SourceConfig::Relational { connection, .. } = &config.source {
        notes.push(match connection {
            super::config::ConnectionRef::Saved { connection_id } => format!(
                "The source is saved SQLLY connection {connection_id}; another machine needs the same connection saved with its own credentials."
            ),
            super::config::ConnectionRef::SqliteFile { path } => {
                format!("The source is the SQLite file {}.", path.display())
            }
        });
    }
    PipelineExport {
        config_file_name: file,
        config_json: config.to_json(),
        shell_example,
        python_example,
        notes,
    }
}

fn file_stem(name: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let stem = stem.trim_matches('-');
    if stem.is_empty() {
        "ingestion".to_owned()
    } else {
        stem.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::ingestion::config::{
        BudgetConfig, ChunkingConfig, CostConfig, DeletePolicy, EmbeddingConfig, FieldMapping,
        PIPELINE_CONFIG_SCHEMA_VERSION, ProviderKind, RetryConfig, TargetConfig, TargetIsolation,
        TokenizerConfig,
    };

    fn sample_config(name: &str, target_path: &str, table: &str) -> PipelineConfig {
        PipelineConfig {
            schema_version: PIPELINE_CONFIG_SCHEMA_VERSION,
            name: name.to_owned(),
            source: SourceConfig::Documents {
                root: PathBuf::from("docs"),
                extensions: vec!["md".to_owned()],
                max_records: 100,
            },
            mapping: FieldMapping::default(),
            chunking: ChunkingConfig::FixedChars {
                max_chars: 200,
                overlap_chars: 20,
            },
            tokenizer: TokenizerConfig::Whitespace,
            embedding: EmbeddingConfig {
                provider: ProviderKind::Fixture,
                model: "fixture".to_owned(),
                revision: "1".to_owned(),
                dimensions: 16,
                batch_size: 8,
                concurrency: 1,
                max_input_tokens: None,
                retry: RetryConfig::default(),
                cost: CostConfig::default(),
                budget: BudgetConfig::default(),
            },
            target: TargetConfig {
                path: PathBuf::from(target_path),
                table: table.to_owned(),
                isolation: TargetIsolation::TestDataset,
            },
            delete_policy: DeletePolicy::Retain,
            indexes: Vec::new(),
            commit_every_records: 16,
            state_dir: None,
        }
    }

    #[test]
    fn shell_example_strips_newlines_and_control_chars_from_pipeline_name() {
        let cfg = sample_config("bad\nrm -rf /\r\0\x1b\"name\"", "/tmp/lance", "docs");
        let exported = export_pipeline(&cfg);
        let comment_line = exported.shell_example.lines().nth(1).unwrap();
        assert!(comment_line.starts_with("# SQLLY ingestion pipeline \""));
        assert!(!exported.shell_example.contains("\nrm -rf /"));
        assert!(!exported.shell_example.contains('\r'));
        assert!(!exported.shell_example.contains('\0'));
        assert!(!exported.shell_example.contains('\x1b'));
    }

    #[test]
    fn python_example_uses_valid_json_string_literals_for_unicode_and_backslashes() {
        let cfg = sample_config("ok", "C:\\data\\café\\日本語", "chunks");
        let exported = export_pipeline(&cfg);
        // Rust Debug `{:?}` emits `\u{e9}`, which is a SyntaxError in Python.
        assert!(!exported.python_example.contains("\\u{"));
        assert!(
            exported
                .python_example
                .contains("lancedb.connect(\"C:\\\\data\\\\café\\\\日本語\")"),
            "{}",
            exported.python_example
        );
        assert!(
            exported
                .python_example
                .contains("db.open_table(\"chunks__test\")")
        );
    }

    #[test]
    fn python_example_uses_current_lancedb_dependency_guidance() {
        let cfg = sample_config("ok", "/tmp/lance", "chunks");
        let exported = export_pipeline(&cfg);
        assert!(
            exported
                .python_example
                .contains(sqlly_retrieval::codegen::PYTHON_DEPENDENCY_GUIDANCE),
            "expected current PYTHON_DEPENDENCY_GUIDANCE in:\n{}",
            exported.python_example
        );
        assert!(
            !exported.python_example.contains("0.25"),
            "stale LanceDB version pin still present:\n{}",
            exported.python_example
        );
    }
}
