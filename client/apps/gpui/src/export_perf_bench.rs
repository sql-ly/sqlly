#![cfg(not(target_arch = "wasm32"))]
//! Deterministic, self-contained `#[ignore]` performance benchmarks for all
//! result-export, spill, dump-render, and selection-export paths.
//!
//! Run in release mode with:
//! `cargo test --release -p sqlly-gpui bench_all_exports -- --ignored --nocapture`

use std::hint::black_box;
use std::time::Instant;

use sqlly_core::{CellValue, ResultColumn, SpillReader, SpillWriter};
use sqlly_datatable::Selection;
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::dump_render;
use sqlly_services::report::xlsx::{Cell, Sheet, SheetColumn, Workbook, plain, workbook};

use crate::background_tasks::TaskProgress;
use crate::export_options::ExportOptions;
use crate::export_stream::{self, ExportSource, PAGE_ROWS};
use crate::result_export;
use crate::result_export_code::{self, CodeLanguage};
use crate::result_grid_menu::selection_export_data;
use crate::results::ExportFormat;

const MIXED_RUNS: usize = 5;
const HEAVY_RUNS: usize = 3;

/// Deterministic SplitMix64 PRNG so every benchmark run produces identical
/// data across platforms without external dependencies.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_i64(&mut self) -> i64 {
        (self.next_u64() % 2_000_000) as i64 - 1_000_000
    }

    fn next_f64(&mut self) -> f64 {
        let whole = (self.next_u64() % 100_000) as f64 - 50_000.0;
        let frac = (self.next_u64() % 10_000) as f64 / 10_000.0;
        whole + frac
    }

    fn next_decimal_string(&mut self) -> String {
        let neg = self.next_u64().is_multiple_of(7);
        let units = self.next_u64() % 1_000_000;
        let cents = self.next_u64() % 100;
        if neg {
            format!("-{units}.{cents:02}")
        } else {
            format!("{units}.{cents:02}")
        }
    }

    /// Generates a deterministic text cell. Roughly 15% of values include
    /// commas, quotes, newlines, XML/HTML metacharacters, pipes, or formula
    /// triggers so escaping and formula-guard paths are exercised.
    fn next_string(&mut self, row_idx: usize, col_idx: usize) -> String {
        let roll = self.next_u64() % 100;
        let id = self.next_u64() % 100_000;
        match roll {
            0..=3 => format!("item_{id}, \"quoted\" value, r{row_idx}c{col_idx}"),
            4..=6 => format!("line1_{id}\nline2_r{row_idx}_c{col_idx}"),
            7..=9 => format!("tag <a&b> 'single' \"double\" {id}"),
            10..=11 => format!("col|pipe|val_{id}_r{row_idx}"),
            12..=14 => format!("=SUM(A1:B2)+{id}"),
            _ => format!("record_{id}_r{row_idx}_c{col_idx}"),
        }
    }
}

struct BenchResult {
    name: &'static str,
    median_ms: f64,
    min_ms: f64,
    max_ms: f64,
    rows: usize,
    bytes: usize,
    runs: usize,
}

impl BenchResult {
    fn rows_per_sec(&self) -> f64 {
        if self.median_ms > 0.0 {
            self.rows as f64 / (self.median_ms / 1_000.0)
        } else {
            0.0
        }
    }

    fn mib_per_sec(&self) -> f64 {
        if self.median_ms > 0.0 && self.bytes > 0 {
            (self.bytes as f64 / (1024.0 * 1024.0)) / (self.median_ms / 1_000.0)
        } else {
            0.0
        }
    }

    fn print_line(&self) {
        if self.bytes > 0 {
            println!(
                "BENCH {}: {:.2} ms (min={:.2}ms, max={:.2}ms, runs={}, rows={}, {:.0} rows/s, {} bytes, {:.1} MiB/s)",
                self.name,
                self.median_ms,
                self.min_ms,
                self.max_ms,
                self.runs,
                self.rows,
                self.rows_per_sec(),
                self.bytes,
                self.mib_per_sec(),
            );
        } else {
            println!(
                "BENCH {}: {:.2} ms (min={:.2}ms, max={:.2}ms, runs={}, rows={}, {:.0} rows/s)",
                self.name,
                self.median_ms,
                self.min_ms,
                self.max_ms,
                self.runs,
                self.rows,
                self.rows_per_sec(),
            );
        }
    }
}

fn bench_with_setup<S, T>(
    name: &'static str,
    runs: usize,
    rows: usize,
    mut setup: impl FnMut() -> S,
    mut f: impl FnMut(S) -> (usize, T),
) -> BenchResult {
    assert!(runs >= 1);
    let mut times = Vec::with_capacity(runs);
    let mut last_bytes = 0usize;
    for _ in 0..runs {
        let state = setup();
        let start = Instant::now();
        let (bytes, out) = f(state);
        let out = black_box(out);
        let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
        drop(out);
        last_bytes = bytes;
        times.push(elapsed_ms);
    }
    times.sort_by(f64::total_cmp);
    let result = BenchResult {
        name,
        median_ms: times[times.len() / 2],
        min_ms: times[0],
        max_ms: times[times.len() - 1],
        rows,
        bytes: last_bytes,
        runs,
    };
    result.print_line();
    result
}

fn bench<T>(
    name: &'static str,
    runs: usize,
    rows: usize,
    mut f: impl FnMut() -> (usize, T),
) -> BenchResult {
    bench_with_setup(name, runs, rows, || (), |()| f())
}

fn print_summary_table(results: &[BenchResult]) {
    println!();
    println!(
        "{:<34} {:>10} {:>10} {:>12} {:>12} {:>10}",
        "Benchmark", "Median ms", "Min ms", "Rows/s", "Bytes", "MiB/s"
    );
    println!("{}", "-".repeat(94));
    for r in results {
        println!(
            "{:<34} {:>10.2} {:>10.2} {:>12.0} {:>12} {:>10.1}",
            r.name,
            r.median_ms,
            r.min_ms,
            r.rows_per_sec(),
            r.bytes,
            r.mib_per_sec(),
        );
    }
}

/// Builds a mixed dataset with 20 columns:
/// 4 ints, 4 floats, 4 DECIMAL(18,2) strings, 6 strings (~15% special chars), 2 nulls.
fn make_mixed_20_dataset(row_count: usize, seed: u64) -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let mut columns = Vec::with_capacity(20);
    for i in 0..4 {
        columns.push(ResultColumn {
            name: format!("int_{i}"),
            data_type: "BIGINT".to_string(),
            nullable: false,
        });
    }
    for i in 0..4 {
        columns.push(ResultColumn {
            name: format!("flt_{i}"),
            data_type: "FLOAT".to_string(),
            nullable: false,
        });
    }
    for i in 0..4 {
        columns.push(ResultColumn {
            name: format!("dec_{i}"),
            data_type: "DECIMAL(18,2)".to_string(),
            nullable: false,
        });
    }
    for i in 0..6 {
        columns.push(ResultColumn {
            name: format!("str_{i}"),
            data_type: "NVARCHAR(200)".to_string(),
            nullable: false,
        });
    }
    for i in 0..2 {
        columns.push(ResultColumn {
            name: format!("nil_{i}"),
            data_type: "NVARCHAR(50)".to_string(),
            nullable: true,
        });
    }

    let mut rng = Rng::new(seed);
    let mut rows = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let mut row = Vec::with_capacity(20);
        for _ in 0..4 {
            row.push(CellValue::I64(rng.next_i64()));
        }
        for _ in 0..4 {
            row.push(CellValue::F64(rng.next_f64()));
        }
        for _ in 0..4 {
            row.push(CellValue::String(rng.next_decimal_string()));
        }
        for c in 0..6 {
            row.push(CellValue::String(rng.next_string(r, c)));
        }
        for _ in 0..2 {
            row.push(CellValue::Null);
        }
        rows.push(row);
    }
    (columns, rows)
}

/// Builds B2: 2,000 rows × 5 cols where 1 column is a 4 KiB `CellValue::Bytes` (~8 MiB raw binary).
fn make_blob_dataset(row_count: usize, seed: u64) -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let columns = vec![
        ResultColumn {
            name: "id".to_string(),
            data_type: "BIGINT".to_string(),
            nullable: false,
        },
        ResultColumn {
            name: "label".to_string(),
            data_type: "NVARCHAR(100)".to_string(),
            nullable: false,
        },
        ResultColumn {
            name: "payload".to_string(),
            data_type: "VARBINARY(MAX)".to_string(),
            nullable: false,
        },
        ResultColumn {
            name: "checksum".to_string(),
            data_type: "BIGINT".to_string(),
            nullable: false,
        },
        ResultColumn {
            name: "note".to_string(),
            data_type: "NVARCHAR(100)".to_string(),
            nullable: true,
        },
    ];

    let mut rng = Rng::new(seed);
    let mut rows = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let mut blob = Vec::with_capacity(4096);
        for _ in 0..(4096 / 8) {
            blob.extend_from_slice(&rng.next_u64().to_le_bytes());
        }
        let note = if r.is_multiple_of(5) {
            CellValue::Null
        } else {
            CellValue::String(rng.next_string(r, 4))
        };
        rows.push(vec![
            CellValue::I64(r as i64 + 1),
            CellValue::String(format!("blob_record_{r:05}")),
            CellValue::Bytes(blob),
            CellValue::I64(rng.next_i64()),
            note,
        ]);
    }
    (columns, rows)
}

/// Builds a `Workbook` mirroring the B1/B3 50,000 × 20 mixed dataset.
fn make_workbook_from_mixed(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> Workbook {
    let sheet_columns: Vec<SheetColumn> = columns
        .iter()
        .map(|col| SheetColumn {
            width: Some(14.0),
            hidden: false,
            number_format: if col.data_type.starts_with("DECIMAL") {
                Some("#,##0.00".to_string())
            } else {
                None
            },
        })
        .collect();
    let header_row: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    let is_decimal: Vec<bool> = columns
        .iter()
        .map(|c| c.data_type.starts_with("DECIMAL"))
        .collect();
    let sheet_rows: Vec<Vec<Cell>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(ci, val)| match val {
                    CellValue::Null => Cell::Empty,
                    CellValue::Bool(b) => Cell::Bool(*b),
                    CellValue::I64(n) => Cell::Number(*n as f64),
                    CellValue::F64(v) => Cell::Number(*v),
                    CellValue::String(s) if is_decimal[ci] => Cell::NumberLiteral(s.clone()),
                    CellValue::String(s) => Cell::Text(s.clone()),
                    CellValue::Bytes(b) => Cell::Text(format!("<{} bytes>", b.len())),
                })
                .collect()
        })
        .collect();
    Workbook {
        sheets: vec![Sheet {
            name: "Results".to_string(),
            columns: sheet_columns,
            header_rows: vec![header_row],
            rows: sheet_rows,
            freeze_columns: 1,
            table: true,
            conditional: Vec::new(),
        }],
        names: Vec::new(),
        images: Vec::new(),
    }
}

/// Builds B6: 100,000 rows × 15 cols mixed dataset for `dump_render::render_insert_batch`.
fn make_dump_15_dataset(row_count: usize, seed: u64) -> (Vec<String>, Vec<Vec<CellValue>>) {
    let mut col_names = Vec::with_capacity(15);
    for i in 0..4 {
        col_names.push(format!("int_{i}"));
    }
    for i in 0..3 {
        col_names.push(format!("flt_{i}"));
    }
    for i in 0..6 {
        col_names.push(format!("str_{i}"));
    }
    for i in 0..2 {
        col_names.push(format!("nil_{i}"));
    }

    let mut rng = Rng::new(seed);
    let mut rows = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let mut row = Vec::with_capacity(15);
        for _ in 0..4 {
            row.push(CellValue::I64(rng.next_i64()));
        }
        for _ in 0..3 {
            row.push(CellValue::F64(rng.next_f64()));
        }
        for c in 0..6 {
            row.push(CellValue::String(rng.next_string(r, c)));
        }
        for _ in 0..2 {
            row.push(CellValue::Null);
        }
        rows.push(row);
    }
    (col_names, rows)
}

fn run_b1(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> Vec<BenchResult> {
    let n = rows.len();
    let csv_opts = ExportOptions::default_for(ExportFormat::Csv);
    let tsv_opts = ExportOptions::default_for(ExportFormat::Tsv);
    let html_opts = ExportOptions::default_for(ExportFormat::Html);
    let md_opts = ExportOptions::default_for(ExportFormat::Markdown);

    vec![
        bench("b1_csv_with", MIXED_RUNS, n, || {
            let s = result_export::csv_with(columns, rows, &csv_opts);
            (s.len(), s)
        }),
        bench("b1_tsv_with", MIXED_RUNS, n, || {
            let s = result_export::tsv_with(columns, rows, &tsv_opts);
            (s.len(), s)
        }),
        bench("b1_json", MIXED_RUNS, n, || {
            let s = result_export::json(columns, rows);
            (s.len(), s)
        }),
        bench("b1_json_lines", MIXED_RUNS, n, || {
            let s = result_export::json_lines(columns, rows);
            (s.len(), s)
        }),
        bench("b1_xml", MIXED_RUNS, n, || {
            let s = result_export::xml(columns, rows);
            (s.len(), s)
        }),
        bench("b1_html_with", MIXED_RUNS, n, || {
            let s = result_export::html_with(columns, rows, &html_opts);
            (s.len(), s)
        }),
        bench("b1_markdown_with", MIXED_RUNS, n, || {
            let s = result_export::markdown_with(columns, rows, &md_opts);
            (s.len(), s)
        }),
        bench("b1_insert_statements_for", MIXED_RUNS, n, || {
            let s = result_export::insert_statements_for(
                DatabaseType::SqlServer,
                columns,
                rows,
                "dbo.BenchmarkRows",
            );
            (s.len(), s)
        }),
        bench("b1_sql_values_for", MIXED_RUNS, n, || {
            let s = result_export::sql_values_for(DatabaseType::SqlServer, columns, rows, "t");
            (s.len(), s)
        }),
        bench("b1_temp_table_sql_for", MIXED_RUNS, n, || {
            let s = result_export::temp_table_sql_for(
                DatabaseType::SqlServer,
                columns,
                rows,
                "BenchmarkRows",
            );
            (s.len(), s)
        }),
        bench("b1_sqlly_export_envelope", MIXED_RUNS, n, || {
            let s = result_export::sqlly_export_envelope(DatabaseType::SqlServer, columns, rows);
            (s.len(), s)
        }),
        bench("b1_code_rust", MIXED_RUNS, n, || {
            let s = result_export_code::generate(CodeLanguage::Rust, columns, rows);
            (s.len(), s)
        }),
        bench("b1_code_typescript", MIXED_RUNS, n, || {
            let s = result_export_code::generate(CodeLanguage::TypeScript, columns, rows);
            (s.len(), s)
        }),
    ]
}

fn run_b2() -> Vec<BenchResult> {
    let (columns, rows) = make_blob_dataset(2_000, 0xB2_0002);
    let n = rows.len();
    let csv_opts = ExportOptions::default_for(ExportFormat::Csv);

    vec![
        bench("b2_blob_csv_with", MIXED_RUNS, n, || {
            let s = result_export::csv_with(&columns, &rows, &csv_opts);
            (s.len(), s)
        }),
        bench("b2_blob_json", MIXED_RUNS, n, || {
            let s = result_export::json(&columns, &rows);
            (s.len(), s)
        }),
        bench("b2_blob_insert_statements_for", MIXED_RUNS, n, || {
            let s = result_export::insert_statements_for(
                DatabaseType::SqlServer,
                &columns,
                &rows,
                "dbo.BinaryBlobs",
            );
            (s.len(), s)
        }),
        bench("b2_blob_xlsx_plain", HEAVY_RUNS, n, || {
            let bytes = plain::excel_xlsx(&columns, &rows, "Blobs", "BlobsTable");
            (bytes.len(), bytes)
        }),
    ]
}

fn run_b3(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> Vec<BenchResult> {
    let n = rows.len();
    let wb = make_workbook_from_mixed(columns, rows);

    vec![
        bench("b3_xlsx_plain", HEAVY_RUNS, n, || {
            let bytes = plain::excel_xlsx(columns, rows, "Results", "ResultsTable");
            (bytes.len(), bytes)
        }),
        bench("b3_xlsx_workbook_write", HEAVY_RUNS, n, || {
            let bytes = workbook::write(&wb);
            (bytes.len(), bytes)
        }),
    ]
}

fn run_b4() -> Vec<BenchResult> {
    const ROW_COUNT: usize = 100_000;
    let (columns, rows) = make_mixed_20_dataset(ROW_COUNT, 0xB4_0004);
    let dir = tempfile::tempdir().expect("tempdir");
    let spill_path = dir.path().join("bench_b4.spill");
    let spill_idx_path = dir.path().join("bench_b4.spill.idx");
    let mut results = Vec::with_capacity(6);

    results.push(bench("b4_spill_write", HEAVY_RUNS, ROW_COUNT, || {
        let mut writer = SpillWriter::create(&spill_path).expect("create spill");
        for row in &rows {
            writer.append(row).expect("append row");
        }
        let reader = writer.finish().expect("finish spill");
        assert_eq!(reader.row_count(), ROW_COUNT);
        drop(reader);
        let data_len = std::fs::metadata(&spill_path).expect("spill meta").len();
        let idx_len = std::fs::metadata(&spill_idx_path).expect("idx meta").len();
        ((data_len + idx_len) as usize, ROW_COUNT)
    }));

    let spill_total_bytes = (std::fs::metadata(&spill_path).expect("spill meta").len()
        + std::fs::metadata(&spill_idx_path).expect("idx meta").len())
        as usize;

    results.push(bench("b4_spill_read", HEAVY_RUNS, ROW_COUNT, || {
        let mut reader = SpillReader::open(&spill_path).expect("open spill");
        let total = reader.row_count();
        let mut offset = 0usize;
        let mut cells_seen = 0usize;
        while offset < total {
            let len = PAGE_ROWS.min(total - offset);
            let page = reader.page(offset, len).expect("read spill page");
            cells_seen += page.len();
            black_box(page);
            offset += len;
        }
        assert_eq!(cells_seen, ROW_COUNT);
        (spill_total_bytes, cells_seen)
    }));

    let spill_path_str = spill_path.to_string_lossy().into_owned();

    let mut run_stream_case =
        |name: &'static str, file_name: &str, format: ExportFormat, gzip: bool| {
            let out_path = dir.path().join(file_name);
            let mut opts = ExportOptions::default_for(format);
            opts.gzip = gzip;
            let final_path = export_stream::gz_path(&out_path, gzip);
            results.push(bench(name, HEAVY_RUNS, ROW_COUNT, || {
                let progress = TaskProgress::default();
                let written = export_stream::run_export(
                    &out_path,
                    format,
                    DatabaseType::SqlServer,
                    &columns,
                    ExportSource::Spill {
                        path: spill_path_str.clone(),
                        total: ROW_COUNT,
                        masking: None,
                    },
                    &progress,
                    &opts,
                )
                .expect("stream export");
                assert_eq!(written as usize, ROW_COUNT);
                let bytes = std::fs::metadata(&final_path).expect("out meta").len() as usize;
                let _ = std::fs::remove_file(&final_path);
                (bytes, written)
            }));
        };

    run_stream_case("b4_stream_spill_csv", "out.csv", ExportFormat::Csv, false);
    run_stream_case(
        "b4_stream_spill_csv_gzip",
        "out_gz.csv",
        ExportFormat::Csv,
        true,
    );
    run_stream_case(
        "b4_stream_spill_jsonl",
        "out.jsonl",
        ExportFormat::JsonLines,
        false,
    );
    run_stream_case(
        "b4_stream_spill_insert",
        "out.sql",
        ExportFormat::Insert,
        false,
    );

    results
}

fn run_b6() -> Vec<BenchResult> {
    const ROW_COUNT: usize = 100_000;
    const BATCH_SIZE: usize = 500;
    let (col_names, rows) = make_dump_15_dataset(ROW_COUNT, 0xB6_0006);

    vec![bench(
        "b6_dump_render_insert_batch",
        MIXED_RUNS,
        ROW_COUNT,
        || {
            let mut total_bytes = 0usize;
            for chunk in rows.chunks(BATCH_SIZE) {
                let sql = dump_render::render_insert_batch(
                    DatabaseType::SqlServer,
                    Some("dbo"),
                    "BenchmarkDump",
                    &col_names,
                    chunk,
                );
                total_bytes += sql.len();
                black_box(sql);
            }
            (total_bytes, total_bytes)
        },
    )]
}

fn run_b7(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> Vec<BenchResult> {
    // 2,000 selected cells scattered across 250 distinct rows × 8 cells/row
    // covering all 20 columns.
    let mut selected = Vec::with_capacity(2_000);
    for i in 0..250usize {
        let row_idx = i * (rows.len() / 250);
        for j in 0..8usize {
            let col_idx = (i * 3 + j * 2) % columns.len();
            selected.push((row_idx, col_idx));
        }
    }
    assert_eq!(selected.len(), 2_000);
    let selection = Selection::Cells(selected);

    vec![bench_with_setup(
        "b7_selection_export_cells",
        MIXED_RUNS,
        rows.len(),
        || rows.to_vec(),
        |owned_rows| {
            let (out_cols, out_rows) = selection_export_data(columns, owned_rows, &selection);
            assert_eq!(out_rows.len(), 250);
            assert_eq!(out_cols.len(), columns.len());
            (0, (out_cols, out_rows))
        },
    )]
}

#[test]
#[ignore]
fn bench_all_exports() {
    let (mixed_cols, mixed_rows) = make_mixed_20_dataset(50_000, 0xB1_0001);

    let mut all = Vec::new();
    all.extend(run_b1(&mixed_cols, &mixed_rows));
    all.extend(run_b2());
    all.extend(run_b3(&mixed_cols, &mixed_rows));
    all.extend(run_b4());
    all.extend(run_b6());
    all.extend(run_b7(&mixed_cols, &mixed_rows));

    print_summary_table(&all);
}

#[test]
#[ignore]
fn bench_b1_mixed_exports() {
    let (mixed_cols, mixed_rows) = make_mixed_20_dataset(50_000, 0xB1_0001);
    let results = run_b1(&mixed_cols, &mixed_rows);
    print_summary_table(&results);
}

#[test]
#[ignore]
fn bench_b2_blob_exports() {
    let results = run_b2();
    print_summary_table(&results);
}

#[test]
#[ignore]
fn bench_b3_xlsx_exports() {
    let (mixed_cols, mixed_rows) = make_mixed_20_dataset(50_000, 0xB1_0001);
    let results = run_b3(&mixed_cols, &mixed_rows);
    print_summary_table(&results);
}

#[test]
#[ignore]
fn bench_b4_spill_and_stream() {
    let results = run_b4();
    print_summary_table(&results);
}

#[test]
#[ignore]
fn bench_b6_dump_render() {
    let results = run_b6();
    print_summary_table(&results);
}

#[test]
#[ignore]
fn bench_b7_selection_cells() {
    let (mixed_cols, mixed_rows) = make_mixed_20_dataset(50_000, 0xB1_0001);
    let results = run_b7(&mixed_cols, &mixed_rows);
    print_summary_table(&results);
}
