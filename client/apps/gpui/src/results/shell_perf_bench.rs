//! Deterministic, self-contained `#[ignore]` performance benchmarks for the
//! GPUI results shell & `sqlly-datatable` integration hot paths.
//!
//! Run with:
//! `cargo test --profile release-ci -p sqlly-gpui --lib bench_shell_hot_paths -- --ignored --nocapture`

use std::hint::black_box;
use std::time::{Duration, Instant};

use sqlly_core::{CellValue, DatabaseType, ResultColumn};
use sqlly_datatable::{
    CellTextStyler as _, CellValue as GridCell, GridState, RgbaColor, RowSource as _,
};

use super::*;
use crate::cell_syntax::{StructuredCellStyler, SyntaxPalette};
use crate::grid_bridge::{
    DEFAULT_TAB_CELLS, auto_column_width, build_grid_config, build_grid_data_owned_with_formats,
    build_grid_data_with_formats, widest_value_cells,
};
use crate::grid_sort::{SortKey, SortSpec};
use crate::preferences::{ResultFormattingPreferences, ResultKind};

const SAMPLE_JOIN_CTE_SQL: &str = r#"-- Quarterly regional order rollup for executive dashboard
WITH recent_orders AS (
    SELECT
        o.order_id,
        o.customer_id,
        o.account_id,
        o.region_id,
        o.currency_code,
        o.status,
        o.quantity,
        o.unit_price,
        o.tax_amount,
        o.shipping_amount,
        o.discount_amount,
        o.created_at,
        o.updated_at
    FROM dbo.orders AS o
    WHERE o.created_at >= '2026-01-01'
      AND o.status IN ('settled', 'shipped', 'pending')
)
SELECT
    ro.order_id, ro.customer_id, c.customer_name, c.segment, c.tier,
    r.region_code, r.region_name, r.country_code, r.timezone,
    a.account_code, a.account_owner, a.credit_limit, a.payment_terms,
    cur.currency_code, cur.fx_rate_usd, ro.status, ro.quantity,
    ro.unit_price, ro.tax_amount, ro.shipping_amount, ro.discount_amount,
    (ro.quantity * ro.unit_price) AS gross_amount,
    (ro.quantity * ro.unit_price - ro.discount_amount + ro.tax_amount) AS net_amount,
    ((ro.quantity * ro.unit_price - ro.discount_amount) * cur.fx_rate_usd) AS net_usd,
    c.is_enterprise, a.is_active, ro.created_at, ro.updated_at,
    c.metadata_json, a.notes
FROM recent_orders AS ro
INNER JOIN dbo.customers AS c ON c.customer_id = ro.customer_id
INNER JOIN dbo.regions AS r ON r.region_id = ro.region_id
LEFT JOIN dbo.accounts AS a ON a.account_id = ro.account_id
LEFT JOIN dbo.currencies AS cur ON cur.currency_code = ro.currency_code
WHERE r.is_enabled = 1 AND c.deleted_at IS NULL
ORDER BY ro.created_at DESC, ro.order_id DESC;"#;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

fn col(name: &str, data_type: &str, nullable: bool) -> ResultColumn {
    ResultColumn {
        name: name.to_string(),
        data_type: data_type.to_string(),
        nullable,
    }
}

fn make_30_columns() -> Vec<ResultColumn> {
    vec![
        col("order_id", "bigint", false),
        col("customer_id", "bigint", false),
        col("customer_name", "nvarchar(120)", false),
        col("segment", "varchar(32)", false),
        col("tier", "varchar(16)", true),
        col("region_code", "varchar(16)", false),
        col("region_name", "nvarchar(64)", false),
        col("country_code", "char(2)", false),
        col("timezone", "varchar(40)", false),
        col("account_code", "varchar(40)", true),
        col("account_owner", "nvarchar(80)", true),
        col("credit_limit", "decimal(18,2)", true),
        col("payment_terms", "varchar(24)", true),
        col("currency_code", "char(3)", false),
        col("fx_rate_usd", "decimal(12,6)", false),
        col("status", "varchar(24)", false),
        col("quantity", "int", false),
        col("unit_price", "decimal(18,2)", false),
        col("tax_amount", "decimal(18,4)", false),
        col("shipping_amount", "decimal(18,2)", false),
        col("discount_amount", "decimal(18,2)", false),
        col("gross_amount", "decimal(18,2)", false),
        col("net_amount", "decimal(18,2)", false),
        col("net_usd", "float", false),
        col("is_enterprise", "bit", false),
        col("is_active", "bit", true),
        col("created_at", "datetime2", false),
        col("updated_at", "datetime2", true),
        col("metadata_json", "jsonb", true),
        col("notes", "nvarchar(max)", true),
    ]
}

fn make_20_columns() -> Vec<ResultColumn> {
    vec![
        col("id", "bigint", false),
        col("order_number", "varchar(32)", false),
        col("customer_name", "nvarchar(120)", false),
        col("region", "varchar(32)", false),
        col("status", "varchar(24)", false),
        col("quantity", "int", false),
        col("unit_price", "decimal(18,2)", false),
        col("subtotal", "float", false),
        col("tax_amount", "decimal(18,4)", false),
        col("total_amount", "float", false),
        col("is_priority", "bit", false),
        col("is_settled", "bit", true),
        col("created_at", "datetime2", false),
        col("updated_at", "timestamp", true),
        col("currency", "char(3)", false),
        col("account_code", "varchar(40)", true),
        col("notes", "nvarchar(max)", true),
        col("payload", "jsonb", true),
        col("metadata", "xml", true),
        col("reference_uuid", "uniqueidentifier", false),
    ]
}

fn make_mixed_core_rows(row_count: usize, col_count: usize) -> Vec<Vec<CellValue>> {
    const REGIONS: &[&str] = &[
        "us-west-2",
        "us-east-1",
        "eu-central-1",
        "ap-northeast-1",
        "sa-east-1",
    ];
    const STATUSES: &[&str] = &["settled", "shipped", "pending", "processing", "cancelled"];
    const CURRENCIES: &[&str] = &["USD", "EUR", "GBP", "JPY", "CAD"];
    const CUSTOMERS: &[&str] = &[
        "Acme Industrial Corp",
        "Northwind Logistics LLC",
        "Globex Precision Systems",
        "Initech Cloud Services",
        "Umbrella BioLabs Inc",
        "Soylent Supply Group",
        "Stark Manufacturing Ltd",
        "Wayne Enterprise Holdings",
    ];

    let mut rng = Rng::new(0x517c_c1b7_2722_0a95);
    let mut rows = Vec::with_capacity(row_count);
    for i in 0..row_count {
        let mut row = Vec::with_capacity(col_count);
        let qty = (rng.next_usize(250) + 1) as i64;
        let unit_cents = (rng.next_usize(95_000) + 100) as i64;
        let unit_price = unit_cents as f64 / 100.0;
        let subtotal = qty as f64 * unit_price;
        let tax = subtotal * 0.0825;
        let total = subtotal + tax;
        let region = REGIONS[rng.next_usize(REGIONS.len())];
        let status = STATUSES[rng.next_usize(STATUSES.len())];
        let currency = CURRENCIES[rng.next_usize(CURRENCIES.len())];
        let customer = CUSTOMERS[rng.next_usize(CUSTOMERS.len())];
        let day = (i % 28) + 1;
        let month = ((i / 28) % 12) + 1;
        let hour = i % 24;
        let minute = (i * 7) % 60;

        for c in 0..col_count {
            let cell = match c {
                0 => CellValue::I64((i + 1) as i64),
                1 => CellValue::String(format!("ORD-2026-{:07}", i + 1)),
                2 => CellValue::String(format!("{customer} #{:03}", i % 512)),
                3 => CellValue::String(region.to_string()),
                4 => CellValue::String(status.to_string()),
                5 => CellValue::I64(qty),
                6 => CellValue::String(format!("{unit_price:.2}")),
                7 => {
                    if i % 17 == 0 {
                        CellValue::Null
                    } else {
                        CellValue::F64(subtotal)
                    }
                }
                8 => CellValue::String(format!("{tax:.4}")),
                9 => CellValue::F64(total),
                10 => CellValue::Bool((i & 1) == 0),
                11 => {
                    if i % 11 == 0 {
                        CellValue::Null
                    } else {
                        CellValue::Bool((i % 3) != 0)
                    }
                }
                12 => CellValue::String(format!(
                    "2026-{month:02}-{day:02}T{hour:02}:{minute:02}:00Z"
                )),
                13 => {
                    if i % 9 == 0 {
                        CellValue::Null
                    } else {
                        CellValue::String(format!(
                            "2026-{month:02}-{day:02} {hour:02}:{minute:02}:15.123"
                        ))
                    }
                }
                14 => CellValue::String(currency.to_string()),
                15 => {
                    if i % 13 == 0 {
                        CellValue::Null
                    } else {
                        CellValue::String(format!("ACCT-{:05}", i % 4_096))
                    }
                }
                16 => match i % 5 {
                    0 => CellValue::Null,
                    1 => CellValue::String(format!(
                        "{{\"source\":\"batch\",\"attempt\":{},\"ok\":true}}",
                        i % 4
                    )),
                    _ => CellValue::String(format!("Standard fulfillment route via {region}")),
                },
                17 => CellValue::String(format!(
                    "{{\"order_id\":{},\"sku\":\"SKU-{:04}\",\"qty\":{qty},\"priority\":{},\"region\":\"{region}\"}}",
                    i + 1,
                    i % 997,
                    (i & 1) == 0
                )),
                18 => {
                    if i % 4 == 0 {
                        CellValue::Null
                    } else {
                        CellValue::String(format!("<meta id=\"{}\" rev=\"1\"/>", i + 1))
                    }
                }
                19 => CellValue::String(format!(
                    "550e8400-e29b-41d4-a716-{:012x}",
                    (i as u64).wrapping_mul(2_654_435_761) & 0xffff_ffff_ffff
                )),
                _ => CellValue::Null,
            };
            row.push(cell);
        }
        rows.push(row);
    }
    rows
}

fn make_grid_rows_for_sort(row_count: usize, col_count: usize) -> Vec<Vec<GridCell>> {
    const BUCKETS: &[&str] = &[
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima",
    ];
    let mut rng = Rng::new(0x9e37_79b9_7f4a_7c15);
    let mut rows = Vec::with_capacity(row_count);
    for i in 0..row_count {
        let mut row = Vec::with_capacity(col_count);
        for c in 0..col_count {
            let cell = match c {
                0 => GridCell::Integer((rng.next_u64() % 200) as i64),
                1 => GridCell::Text(format!("ORD-{:06}", rng.next_usize(100_000))),
                2 => GridCell::Text(BUCKETS[rng.next_usize(BUCKETS.len())].to_string()),
                3 => {
                    if i % 23 == 0 {
                        GridCell::None
                    } else {
                        GridCell::Text(format!(
                            "{}-{:03}",
                            BUCKETS[rng.next_usize(BUCKETS.len())],
                            rng.next_usize(256)
                        ))
                    }
                }
                4 => GridCell::Decimal((rng.next_usize(100_000) as f64) / 100.0),
                5 => GridCell::Integer((rng.next_u64() % 50_000) as i64),
                6 => GridCell::Boolean((rng.next_u64() & 1) == 0),
                7 => GridCell::Integer((i as i64) * 3 - 75_000),
                8 => GridCell::Text(format!("tag-{}", rng.next_usize(64))),
                _ => GridCell::Decimal((rng.next_usize(10_000) as f64) * 0.01),
            };
            row.push(cell);
        }
        rows.push(row);
    }
    rows
}

fn median_duration(mut samples: Vec<Duration>) -> Duration {
    assert!(
        !samples.is_empty(),
        "benchmark requires at least one sample"
    );
    samples.sort_unstable();
    samples[samples.len() / 2]
}

fn bench_iters<T>(warmup: usize, iters: usize, mut f: impl FnMut() -> T) -> Duration {
    for _ in 0..warmup {
        black_box(f());
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let start = Instant::now();
        black_box(f());
        samples.push(start.elapsed());
    }
    median_duration(samples)
}

fn bench_iters_with_setup<S, T>(
    warmup: usize,
    iters: usize,
    mut setup: impl FnMut() -> S,
    mut f: impl FnMut(S) -> T,
) -> Duration {
    for _ in 0..warmup {
        let state = setup();
        black_box(f(state));
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let state = setup();
        let start = Instant::now();
        black_box(f(state));
        samples.push(start.elapsed());
    }
    median_duration(samples)
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000_000.0
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

#[cfg(not(target_arch = "wasm32"))]
struct TempSpillGuard(String);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for TempSpillGuard {
    fn drop(&mut self) {
        crate::spill_pager::remove_spill_files(&self.0);
    }
}

fn bench_1_layout_key_and_sig_per_frame() {
    let cols = make_30_columns();
    let sql = black_box(SAMPLE_JOIN_CTE_SQL);
    let median = bench_iters(50, 1_000, || {
        let key = crate::column_layout::key_for(
            "prod-sql-01.internal",
            "analytics_warehouse",
            "dbo",
            sql,
        );
        let sig = crate::column_layout::signature_for(&cols);
        (key, sig)
    });
    println!(
        "[1] shell_layout_key_and_sig_per_frame (25-line CTE+JOIN, 30 cols, 1000 iters): {:>8.2} µs/call",
        us(median)
    );
}

fn bench_2_render_sql_reparse_per_frame() {
    let sql = black_box(SAMPLE_JOIN_CTE_SQL);
    let median = bench_iters(50, 1_000, || {
        let locks = crate::sqlly_directive::lock_blocks(sql);
        let t1 = crate::column_layout::single_table_target(sql);
        let t2 = crate::column_layout::single_table_target(sql);
        let count_wrap = crate::count_query::count_wrapper_sql(DatabaseType::SqlServer, sql);
        let select_only = sqlly_intel::query::safety::classify_select_only(sql).select_only;
        (
            locks.len(),
            t1.is_some(),
            t2.is_some(),
            count_wrap.is_ok(),
            select_only,
        )
    });
    println!(
        "[2] shell_render_sql_reparse_per_frame (lock_blocks + 2x single_table + count_wrap + select_only, 1000 iters): {:>8.2} µs/frame",
        us(median)
    );
}

fn bench_3_grid_build_and_double_clone_50k() {
    let cols = make_20_columns();
    let source_rows = make_mixed_core_rows(50_000, 20);
    let formatting = ResultFormattingPreferences::default();
    let db = Some(DatabaseType::Postgres);

    // Current `ensure_grid_for_slot` path: `owned_rows_for_grid` clones `rs.rows`,
    // then `build_grid_data_owned_with_formats` is given `owned_rows.clone()`.
    let double_clone = bench_iters(1, 5, || {
        let owned_rows = source_rows.clone();
        let data = build_grid_data_owned_with_formats(
            db,
            &cols,
            owned_rows.clone(),
            &[],
            Some(&formatting),
        )
        .expect("grid data");
        assert_eq!(data.rows.len(), 50_000);
        (data.rows.len(), owned_rows.len())
    });

    // Single clone + owned build (`owned_rows.clone()` + `build_grid_data_owned_with_formats`).
    let single_clone = bench_iters(1, 5, || {
        let data = build_grid_data_owned_with_formats(
            db,
            &cols,
            source_rows.clone(),
            &[],
            Some(&formatting),
        )
        .expect("grid data");
        assert_eq!(data.rows.len(), 50_000);
        data.rows.len()
    });

    // Direct borrow build (`build_grid_data_with_formats` — no Vec<Vec<CellValue>> clone).
    let direct_borrow = bench_iters(1, 5, || {
        let data = build_grid_data_with_formats(db, &cols, &source_rows, &[], Some(&formatting))
            .expect("grid data");
        assert_eq!(data.rows.len(), 50_000);
        data.rows.len()
    });

    // Direct move into owned build (clone performed outside the timer).
    let direct_move = bench_iters_with_setup(
        1,
        5,
        || source_rows.clone(),
        |moved_rows| {
            let data =
                build_grid_data_owned_with_formats(db, &cols, moved_rows, &[], Some(&formatting))
                    .expect("grid data");
            assert_eq!(data.rows.len(), 50_000);
            data.rows.len()
        },
    );

    println!("[3] shell_grid_build_and_double_clone_50k (50,000 x 20 mixed rows, 5 iters):");
    println!(
        "      double_clone + owned_build (ensure_grid_for_slot): {:>8.2} ms",
        ms(double_clone)
    );
    println!(
        "      single_clone + owned_build:                        {:>8.2} ms",
        ms(single_clone)
    );
    println!(
        "      direct_borrow (build_grid_data_with_formats):      {:>8.2} ms",
        ms(direct_borrow)
    );
    println!(
        "      direct_move   (owned build without clone):         {:>8.2} ms",
        ms(direct_move)
    );
}

fn bench_4_auto_size_20k_rows() {
    let cols = make_20_columns();
    let core_rows = make_mixed_core_rows(20_000, 20);
    let formatting = ResultFormattingPreferences::default();
    let db = Some(DatabaseType::Postgres);
    let cap = formatting.auto_size_max_chars;

    let data = build_grid_data_with_formats(db, &cols, &core_rows, &[], Some(&formatting))
        .expect("grid data");
    let config = build_grid_config(db, &formatting, &cols);

    gpui::TestAppContext::single().update(|cx| {
        let mut state = GridState::new(data, config, cx.focus_handle());

        let measure_only = bench_iters(1, 7, || {
            let mut widest = vec![0usize; cols.len()];
            for row in &state.data.rows {
                for (col_idx, widest_slot) in widest.iter_mut().enumerate() {
                    let cell = &row[col_idx];
                    let fmt = &state.resolved_formats[col_idx];
                    let text = sqlly_datatable::format::format_cell(cell, fmt).0;
                    *widest_slot =
                        (*widest_slot).max(widest_value_cells([text.as_str()], DEFAULT_TAB_CELLS));
                }
            }
            let mut width_sum = 0.0f32;
            for (col_idx, def) in cols.iter().enumerate() {
                width_sum += auto_column_width(&def.name, widest[col_idx], cap);
            }
            width_sum
        });

        let recompute_only = bench_iters(1, 7, || {
            state.recompute();
            state.display_row_count()
        });

        let combined = bench_iters(1, 7, || {
            let mut widest = vec![0usize; cols.len()];
            for row in &state.data.rows {
                for (col_idx, widest_slot) in widest.iter_mut().enumerate() {
                    let cell = &row[col_idx];
                    let fmt = &state.resolved_formats[col_idx];
                    let text = sqlly_datatable::format::format_cell(cell, fmt).0;
                    *widest_slot =
                        (*widest_slot).max(widest_value_cells([text.as_str()], DEFAULT_TAB_CELLS));
                }
            }
            for (col_idx, def) in cols.iter().enumerate() {
                state.data.columns[col_idx].width =
                    auto_column_width(&def.name, widest[col_idx], cap);
            }
            state.recompute();
            state.display_row_count()
        });

        println!("[4] shell_auto_size_20k_rows (20,000 x 20 rows, 7 iters):");
        println!(
            "      format_cell + widest_value_cells + width calc:     {:>8.2} ms",
            ms(measure_only)
        );
        println!(
            "      GridState::recompute():                            {:>8.2} ms",
            ms(recompute_only)
        );
        println!(
            "      combined (measure + apply widths + recompute):     {:>8.2} ms",
            ms(combined)
        );
    });
}

fn bench_5_selection_stats_50k_rows() {
    let rows = make_mixed_core_rows(50_000, 20);
    let prefs = ResultFormattingPreferences::default();

    // Numeric column (col 7 = subtotal, F64 with ~6% NULLs).
    let num_col = 7usize;
    let whole_row_numeric = bench_iters(1, 9, || {
        let values: Vec<CellValue> = (0..rows.len())
            .filter_map(|ri| rows.get(ri).cloned().and_then(|r| r.get(num_col).cloned()))
            .collect();
        let text = crate::selection_stats::footer(&values, ResultKind::Decimal, &prefs)
            .expect("numeric footer");
        text.len()
    });
    let single_col_numeric = bench_iters(1, 9, || {
        let values: Vec<CellValue> = rows
            .iter()
            .filter_map(|r| r.get(num_col).cloned())
            .collect();
        let text = crate::selection_stats::footer(&values, ResultKind::Decimal, &prefs)
            .expect("numeric footer");
        text.len()
    });

    // Text column (col 2 = customer_name).
    let text_col = 2usize;
    let whole_row_text = bench_iters(1, 9, || {
        let values: Vec<CellValue> = (0..rows.len())
            .filter_map(|ri| rows.get(ri).cloned().and_then(|r| r.get(text_col).cloned()))
            .collect();
        let text =
            crate::selection_stats::footer(&values, ResultKind::Text, &prefs).expect("text footer");
        text.len()
    });
    let single_col_text = bench_iters(1, 9, || {
        let values: Vec<CellValue> = rows
            .iter()
            .filter_map(|r| r.get(text_col).cloned())
            .collect();
        let text =
            crate::selection_stats::footer(&values, ResultKind::Text, &prefs).expect("text footer");
        text.len()
    });

    println!("[5] shell_selection_stats_50k_rows (50,000 x 20 rows, 9 iters):");
    println!(
        "      numeric col — whole-row clone + footer:            {:>8.2} ms",
        ms(whole_row_numeric)
    );
    println!(
        "      numeric col — single-col extract + footer:         {:>8.2} ms",
        ms(single_col_numeric)
    );
    println!(
        "      text col    — whole-row clone + footer:            {:>8.2} ms",
        ms(whole_row_text)
    );
    println!(
        "      text col    — single-col extract + footer:         {:>8.2} ms",
        ms(single_col_text)
    );
}

#[cfg(not(target_arch = "wasm32"))]
fn bench_6_spill_row_source_scan_100k() {
    let total = 100_000usize;
    let cols: Vec<ResultColumn> = make_20_columns().into_iter().take(10).collect();
    let rows = make_mixed_core_rows(total, 10);

    let mut path = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    path.push(format!(
        "sqlly_shell_perf_spill_{}_{}.bin",
        std::process::id(),
        nanos
    ));
    let path_str = path.to_string_lossy().to_string();
    let _guard = TempSpillGuard(path_str.clone());

    let write_start = Instant::now();
    let mut writer = sqlly_core::SpillWriter::create(&path).expect("create temp spill file");
    for row in &rows {
        writer.append(row).expect("append spill row");
    }
    writer.finish().expect("finish spill file");
    let write_elapsed = write_start.elapsed();
    drop(rows);

    let source = SpillRowSource {
        path: path_str,
        total,
        columns: cols,
        format_hints: Vec::new(),
        formatting: ResultFormattingPreferences::default(),
        db: Some(DatabaseType::Postgres),
    };

    let scan_median = bench_iters(1, 5, || {
        let mut visited = 0usize;
        let mut cell_sum = 0usize;
        source
            .scan(&mut |row| {
                visited += 1;
                cell_sum = cell_sum.wrapping_add(row.len());
                true
            })
            .expect("SpillRowSource::scan");
        assert_eq!(visited, total);
        cell_sum
    });

    let rows_per_sec = total as f64 / scan_median.as_secs_f64();
    println!("[6] shell_spill_row_source_scan_100k (100,000 x 10 rows, 5 iters):");
    println!(
        "      SpillWriter write 100k rows (setup):               {:>8.2} ms",
        ms(write_elapsed)
    );
    println!(
        "      SpillRowSource::scan 100k rows (median):           {:>8.2} ms ({:.0} rows/s)",
        ms(scan_median),
        rows_per_sec
    );
}

#[cfg(target_arch = "wasm32")]
fn bench_6_spill_row_source_scan_100k() {
    println!("[6] shell_spill_row_source_scan_100k: skipped on wasm32");
}

fn bench_7_structured_cell_styler_10k() {
    let cols = make_20_columns();
    let palette = SyntaxPalette {
        key: RgbaColor::new(0.4, 0.7, 0.9, 1.0),
        string: RgbaColor::new(0.5, 0.8, 0.4, 1.0),
        number: RgbaColor::new(0.9, 0.6, 0.3, 1.0),
        constant: RgbaColor::new(0.8, 0.4, 0.8, 1.0),
        punctuation: RgbaColor::new(0.6, 0.6, 0.6, 1.0),
        tag: RgbaColor::new(0.3, 0.6, 0.9, 1.0),
        comment: RgbaColor::new(0.5, 0.5, 0.5, 1.0),
    };
    let styler = StructuredCellStyler::for_columns(Some(DatabaseType::Postgres), &cols, palette)
        .expect("styler for 20-column schema");

    let json_text = black_box(
        r#"{"order_id":42198,"customer":"Acme Industrial Corp","region":"us-west-2","items":[{"sku":"WIDGET-09","qty":12,"price":49.95}],"priority":true,"coupon":null,"tags":["b2b","rush"]}"#,
    );
    let plain_text =
        black_box("Standard fulfillment route via us-west-2 regional hub; no exceptions noted.");

    let declared_json = bench_iters(2, 11, || {
        let mut total_spans = 0usize;
        for _ in 0..10_000 {
            total_spans += styler.spans("payload", json_text).len();
        }
        assert!(total_spans > 0);
        total_spans
    });

    let sniffed_json = bench_iters(2, 11, || {
        let mut total_spans = 0usize;
        for _ in 0..10_000 {
            total_spans += styler.spans("notes", json_text).len();
        }
        assert!(total_spans > 0);
        total_spans
    });

    let sniffed_plain = bench_iters(2, 11, || {
        let mut total_spans = 0usize;
        for _ in 0..10_000 {
            total_spans += styler.spans("notes", plain_text).len();
        }
        assert_eq!(total_spans, 0);
        total_spans
    });

    println!("[7] shell_structured_cell_styler_10k (20-col schema, 10,000 calls/iter, 11 iters):");
    println!(
        "      declared jsonb column:                             {:>8.2} ms ({:.0} ns/call)",
        ms(declared_json),
        declared_json.as_nanos() as f64 / 10_000.0
    );
    println!(
        "      sniffed text col (JSON payload):                   {:>8.2} ms ({:.0} ns/call)",
        ms(sniffed_json),
        sniffed_json.as_nanos() as f64 / 10_000.0
    );
    println!(
        "      sniffed text col (plain prose miss):               {:>8.2} ms ({:.0} ns/call)",
        ms(sniffed_plain),
        sniffed_plain.as_nanos() as f64 / 10_000.0
    );
}

fn bench_8_secondary_sort_50k() {
    let rows = make_grid_rows_for_sort(50_000, 10);
    let spec = SortSpec {
        keys: vec![
            SortKey {
                column: 0,
                descending: false,
            },
            SortKey {
                column: 3,
                descending: false,
            },
            SortKey {
                column: 5,
                descending: true,
            },
        ],
    };

    let median = bench_iters_with_setup(
        1,
        7,
        || (0..rows.len()).collect::<Vec<usize>>(),
        |mut indices| {
            spec.order_secondary(&rows, &mut indices);
            indices[0] ^ indices[indices.len() - 1]
        },
    );

    println!(
        "[8] shell_secondary_sort_50k (50,000 x 10 rows, 2 secondary keys, 7 iters): {:>8.2} ms",
        ms(median)
    );
}

fn bench_9_cached_frame_and_autosize_after() {
    let cols_30 = make_30_columns();
    let cols_20 = make_20_columns();
    let core_rows_20k = make_mixed_core_rows(20_000, 20);
    let formatting = ResultFormattingPreferences::default();
    let db = Some(DatabaseType::Postgres);
    let cap = formatting.auto_size_max_chars;

    // 9a: Live ResultsView steady-state scroll frame (note_possible_layout_change + cached render metadata).
    let mut app_cx = gpui::TestAppContext::single();
    ensure_components_initialized(&mut app_cx);
    let (view, cx) = app_cx.add_window_view(|_window, cx| ResultsView::new(cx));
    view.update(cx, |v, cx| {
        v.set_layout_scope(Some(crate::column_layout::LayoutScope {
            server: "prod-sql-01.internal".into(),
            database: "analytics_warehouse".into(),
            default_schema: "dbo".into(),
            ..Default::default()
        }));
        v.set_query_sql(SAMPLE_JOIN_CTE_SQL, cx);
        v.handle_event(
            QueryEvent::ResultSet {
                index: 0,
                columns: cols_30.clone(),
            },
            cx,
        );
        v.handle_event(
            QueryEvent::Rows {
                index: 0,
                rows: make_mixed_core_rows(5, 30),
            },
            cx,
        );
        v.handle_event(QueryEvent::Completed { elapsed_ms: 1 }, cx);
        // Prime caches once (first frame after completion).
        v.note_possible_layout_change(0, cx);
        let _ = (
            v.query_meta_has_lock_block(),
            v.query_meta_has_single_table(),
            v.total_count_link_visible(0),
            v.last_sql_is_select_only(),
            v.has_masked_columns(0),
        );
    });

    let layout_check_after = view.update(cx, |v, cx| {
        bench_iters(50, 1_000, || {
            v.note_possible_layout_change(0, cx);
            v.applied_layouts.len()
        })
    });

    let render_meta_after = view.read_with(cx, |v, _| {
        bench_iters(50, 1_000, || {
            let lock = v.query_meta_has_lock_block();
            let t1 = v.query_meta_has_single_table();
            let t2 = v.query_meta_has_single_table();
            let count = v.total_count_link_visible(0);
            let sel = v.last_sql_is_select_only();
            let mask = v.has_masked_columns(0);
            (lock, t1, t2, count, sel, mask)
        })
    });

    // 9b: New scratch-buffer `format_cell_into` auto-size without `recompute()` on 20k x 20 rows.
    let data = build_grid_data_with_formats(db, &cols_20, &core_rows_20k, &[], Some(&formatting))
        .expect("grid data");
    let config = build_grid_config(db, &formatting, &cols_20);
    let autosize_after = cx.update(|_w, cx| {
        let state = GridState::new(data, config, cx.focus_handle());
        bench_iters(1, 7, || {
            let mut widest = vec![0usize; cols_20.len()];
            let mut scratch = String::with_capacity(64);
            let mut active: Vec<usize> = (0..cols_20.len()).collect();
            for row in &state.data.rows {
                let mut i = 0;
                while i < active.len() {
                    let col_idx = active[i];
                    let cell = &row[col_idx];
                    let fmt = &state.resolved_formats[col_idx];
                    scratch.clear();
                    sqlly_datatable::format::format_cell_into(cell, fmt, &mut scratch);
                    let w = widest_value_cells([scratch.as_str()], DEFAULT_TAB_CELLS);
                    if w > widest[col_idx] {
                        widest[col_idx] = w;
                    }
                    if cap > 0 && widest[col_idx] >= cap as usize {
                        active.swap_remove(i);
                    } else {
                        i += 1;
                    }
                }
                if active.is_empty() {
                    break;
                }
            }
            let mut width_sum = 0.0f32;
            for (col_idx, def) in cols_20.iter().enumerate() {
                width_sum += auto_column_width(&def.name, widest[col_idx], cap);
            }
            width_sum
        })
    });

    println!("[9] shell_cached_frame_and_autosize_after (live ResultsView + format_cell_into):");
    println!(
        "      note_possible_layout_change steady-state (30 cols): {:>8.2} µs/call",
        us(layout_check_after)
    );
    println!(
        "      render cached query+mask metadata per frame:        {:>8.2} µs/frame",
        us(render_meta_after)
    );
    println!(
        "      auto_size format_cell_into + cap early-exit (20k):  {:>8.2} ms",
        ms(autosize_after)
    );
}

#[test]
#[ignore]
fn bench_shell_hot_paths() {
    println!("\n=== GPUI Shell & sqlly-datatable Integration Hot Paths ===");
    bench_1_layout_key_and_sig_per_frame();
    bench_2_render_sql_reparse_per_frame();
    bench_3_grid_build_and_double_clone_50k();
    bench_4_auto_size_20k_rows();
    bench_5_selection_stats_50k_rows();
    bench_6_spill_row_source_scan_100k();
    bench_7_structured_cell_styler_10k();
    bench_8_secondary_sort_50k();
    bench_9_cached_frame_and_autosize_after();
    println!("==========================================================\n");
}
