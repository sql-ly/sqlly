//! Spec §9.1 "every exported snippet runs": generated Python transfer scripts and Python
//! schema code are executed against small local fixtures.
//!
//! The interpreter is `$SQLLY_SNIPPET_PYTHON` when set, otherwise `python3`. When it cannot
//! `import lancedb, lance` the tests print why and pass without running anything.
//!
//! Generated Rust (`main.rs` transfer scripts, `RustLanceDb` schema code) is not compiled
//! here: it needs a fresh cargo project resolving `lance`/`lancedb` and their dependency
//! graph, which a test cannot do offline in reasonable time.

mod common;

use std::fs::File;
use std::path::Path;
use std::process::Command;

use common::{embedded_fixture, raw_fixture};
use futures::TryStreamExt;
use parquet::file::reader::{FileReader, SerializedFileReader};
use sqlly_lance::*;

fn python() -> Option<String> {
    let python = std::env::var("SQLLY_SNIPPET_PYTHON").unwrap_or_else(|_| "python3".to_owned());
    match Command::new(&python)
        .args(["-c", "import lancedb, lance"])
        .output()
    {
        Ok(output) if output.status.success() => Some(python),
        Ok(output) => {
            eprintln!(
                "SKIPPED: `{python} -c \"import lancedb, lance\"` failed ({}); set SQLLY_SNIPPET_PYTHON to an interpreter with lancedb==0.42.1 and pylance==15.0.0 to run exported snippets",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            None
        }
        Err(error) => {
            eprintln!(
                "SKIPPED: could not start `{python}` ({error}); set SQLLY_SNIPPET_PYTHON to run exported snippets"
            );
            None
        }
    }
}

fn run_python(python: &str, cwd: &Path, script: &Path, args: &[&Path]) -> std::process::Output {
    Command::new(python)
        .arg("-I")
        .arg(script)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap()
}

fn assert_ran(output: &std::process::Output, script: &Path) {
    assert!(
        output.status.success(),
        "{} failed:\n--- stderr ---\n{}\n--- script ---\n{}",
        script.display(),
        String::from_utf8_lossy(&output.stderr),
        std::fs::read_to_string(script)
            .unwrap_or_default()
            .replace("\r\n", "\n")
    );
}

async fn lance_rows(path: &Path) -> usize {
    let adapter = LanceAdapter::open_raw(path).await.unwrap();
    let table = adapter
        .list_tables(TablePageRequest::default(), &CancellationToken::new())
        .await
        .unwrap()
        .tables
        .remove(0)
        .name;
    let mut scan = ScanRequest::new(table);
    scan.limit = MAX_SCAN_LIMIT;
    adapter
        .scan(scan, CancellationToken::new())
        .await
        .unwrap()
        .stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .iter()
        .map(RecordBatch::num_rows)
        .sum()
}

fn parquet_rows(path: &Path) -> usize {
    let reader = SerializedFileReader::new(File::open(path).unwrap()).unwrap();
    reader.metadata().file_metadata().num_rows() as usize
}

fn ipc_rows(path: &Path) -> usize {
    arrow_ipc::reader::FileReader::try_new(File::open(path).unwrap(), None)
        .unwrap()
        .map(|batch| batch.unwrap().num_rows())
        .sum()
}

fn text_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap()
        .replace("\r\n", "\n")
        .lines()
        .filter(|line| !line.is_empty())
        .count()
}

struct Step {
    name: &'static str,
    source: std::path::PathBuf,
    recipe: TransferRecipe,
}

fn step(
    name: &'static str,
    source: &Path,
    source_format: DatasetFormat,
    target_format: RecipeFormat,
    columns: Option<Vec<String>>,
) -> Step {
    let mut recipe = TransferRecipe::new(source_format, target_format);
    recipe.columns = columns;
    // Small batches so every script crosses a batch boundary on the fixture.
    recipe.batch_rows = 2;
    Step {
        name,
        source: source.to_path_buf(),
        recipe,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn generated_python_transfer_scripts_run_and_preserve_row_counts() {
    let Some(python) = python() else {
        return;
    };
    let fixture = raw_fixture().await;
    let rows = lance_rows(&fixture.dataset).await;
    assert!(rows > 0);
    let work = tempfile::tempdir().unwrap();
    let out = work.path();
    let text_columns = Some(vec!["id".to_owned(), "text".to_owned()]);

    let parquet = out.join("lance_to_parquet.out");
    let ipc = out.join("lance_to_ipc.out");
    let lance = fixture.dataset.clone();
    let steps = [
        step(
            "lance_to_parquet",
            &lance,
            DatasetFormat::Lance,
            RecipeFormat::Parquet,
            None,
        ),
        step(
            "lance_to_ipc",
            &lance,
            DatasetFormat::Lance,
            RecipeFormat::ArrowIpc,
            None,
        ),
        step(
            "lance_to_csv",
            &lance,
            DatasetFormat::Lance,
            RecipeFormat::Csv,
            text_columns.clone(),
        ),
        step(
            "lance_to_jsonl",
            &lance,
            DatasetFormat::Lance,
            RecipeFormat::JsonLines,
            None,
        ),
        step(
            "parquet_to_lance",
            &parquet,
            DatasetFormat::Parquet,
            RecipeFormat::Lance,
            None,
        ),
        step(
            "ipc_to_lance",
            &ipc,
            DatasetFormat::ArrowIpc,
            RecipeFormat::Lance,
            None,
        ),
        step(
            "parquet_to_csv",
            &parquet,
            DatasetFormat::Parquet,
            RecipeFormat::Csv,
            text_columns,
        ),
        step(
            "ipc_to_parquet",
            &ipc,
            DatasetFormat::ArrowIpc,
            RecipeFormat::Parquet,
            None,
        ),
    ];
    for Step {
        name,
        source,
        recipe,
    } in steps
    {
        let target_format = recipe.target_format;
        let generated = generate_transfer_code(&recipe, TransferCodeLanguage::Python).unwrap();
        let script = out.join(format!("{name}.py"));
        std::fs::write(&script, &generated.code).unwrap();
        let target = if target_format == RecipeFormat::Lance {
            out.join(format!("{name}.lance"))
        } else {
            out.join(format!("{name}.out"))
        };
        let output = run_python(&python, out, &script, &[&source, &target]);
        assert_ran(&output, &script);
        let written = match target_format {
            RecipeFormat::Lance => lance_rows(&target).await,
            RecipeFormat::Parquet => parquet_rows(&target),
            RecipeFormat::ArrowIpc => ipc_rows(&target),
            RecipeFormat::Csv => text_lines(&target) - 1,
            RecipeFormat::JsonLines => text_lines(&target),
        };
        assert_eq!(written, rows, "{name}");

        // Scripts refuse to overwrite an existing target.
        let again = run_python(&python, out, &script, &[&source, &target]);
        assert!(!again.status.success(), "{name} overwrote its target");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn generated_python_schema_code_runs_and_recreates_the_schema() {
    let Some(python) = python() else {
        return;
    };
    let raw = raw_fixture().await;
    let embedded = embedded_fixture().await;
    let cancel = CancellationToken::new();
    let raw_adapter = LanceAdapter::open_raw(&raw.dataset).await.unwrap();
    let embedded_adapter = LanceAdapter::open_embedded(&embedded.root).await.unwrap();
    let schemas = [
        raw_adapter.schema("items", None, &cancel).await.unwrap(),
        embedded_adapter
            .schema("lookup", None, &cancel)
            .await
            .unwrap(),
    ];
    for schema in schemas {
        let work = tempfile::tempdir().unwrap();
        let script = work.path().join("schema.py");
        let code = export_schema_code(&schema, SchemaExportFormat::PythonLanceDb);
        // The export creates the empty table next to the script; append a check that the
        // created table has the exported field names, in order.
        let names: Vec<String> = schema
            .arrow_schema
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect();
        let check = format!(
            "\nimport json as _json\nassert db.open_table({table}).schema.names == _json.loads({names})\n",
            table = serde_json::to_string(&schema.table).unwrap(),
            names = serde_json::to_string(&serde_json::to_string(&names).unwrap()).unwrap(),
        );
        std::fs::write(&script, format!("{code}\n{check}")).unwrap();
        let output = run_python(&python, work.path(), &script, &[]);
        assert_ran(&output, &script);
        assert!(
            work.path()
                .join("path/to/lancedb")
                .join(format!("{}.lance", schema.table))
                .is_dir()
        );
    }
}

/// With `SQLLY_SNIPPET_RUST_DIR` set, writes the generated Rust transfer programs there as
/// `transfer_{source}_to_{target}.rs` for a manual `cargo check` in a scratch project.
#[test]
fn rust_transfer_programs_can_be_written_for_manual_compile_checks() {
    let Some(root) = std::env::var_os("SQLLY_SNIPPET_RUST_DIR") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    std::fs::create_dir_all(&root).unwrap();
    let sources = [
        DatasetFormat::Lance,
        DatasetFormat::Parquet,
        DatasetFormat::ArrowIpc,
    ];
    let targets = [
        RecipeFormat::Lance,
        RecipeFormat::Parquet,
        RecipeFormat::ArrowIpc,
        RecipeFormat::Csv,
        RecipeFormat::JsonLines,
    ];
    for source in sources {
        for target in targets {
            let mut recipe = TransferRecipe::new(source, target);
            recipe.columns = Some(vec!["id".to_owned(), "text".to_owned()]);
            let Ok(generated) = generate_transfer_code(&recipe, TransferCodeLanguage::Rust) else {
                continue;
            };
            let name = format!("transfer_{source:?}_to_{target:?}").to_lowercase();
            std::fs::write(root.join(format!("{name}.rs")), generated.code).unwrap();
        }
    }
}
