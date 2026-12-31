//! Scale benchmarks for IntelliSense completion, statement splitting, model
//! snapshot ingestion, and symbol-mode fuzzy matching.
//!
//! Fixtures are deterministic and sized to mirror large production schemas
//! (3,000–5,000 tables across 8 schemas × 12 columns each, 1–2 foreign keys per
//! table, 500 stored procedures) and large editor buffers (~5,000 lines / ~250 KB
//! SQL scripts with the cursor near the bottom).

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use sqlly_core::{DatabaseType, ObjectKind as CoreObjectKind};
use sqlly_intel::intellisense::{
    AcceptHistory, CompletionCatalog, CompletionObject, FkRelation, default_snippets,
};
use sqlly_intel::modelengine::intellisense::{
    CompletionMode, CompletionRequest as SymbolCompletionRequest, complete_symbols,
};
use sqlly_lang::sqllex::split_statements;
use sqlly_lang::sqlmodel::{
    ColumnDef, Dialect, Fidelity, ForeignKeyDef, IncompleteRegions, ModelSnapshot, ObjectBody,
    ObjectFragment, ObjectKind, ObjectRef, Provenance, SqlName, TableBody, TypeRef,
};
use sqlly_services::intellisense::{
    CompletionRequest, DefaultIntellisense, IntelliSenseRuleConfig, IntelliSenseTriggerKind,
    IntellisenseService, ProcedureInfo, ProcedureParameter, RankingHints, default_config_text,
    parse as parse_rules,
};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::hint::black_box;

const SCHEMAS: [&str; 8] = [
    "dbo",
    "sales",
    "hr",
    "audit",
    "inventory",
    "finance",
    "reporting",
    "analytics",
];

const COLUMNS_PER_TABLE: usize = 12;

const COLUMN_ROOTS: [&str; 32] = [
    "Account",
    "Amount",
    "Audit",
    "Balance",
    "Batch",
    "Billing",
    "Category",
    "Channel",
    "Code",
    "Company",
    "Cost",
    "Country",
    "Created",
    "Currency",
    "Customer",
    "Department",
    "Discount",
    "Effective",
    "Employee",
    "Entity",
    "Event",
    "Fiscal",
    "Invoice",
    "Item",
    "Ledger",
    "Location",
    "Metric",
    "Order",
    "Payment",
    "Period",
    "Product",
    "Status",
];

fn schema_for(index: usize) -> &'static str {
    SCHEMAS[index % SCHEMAS.len()]
}

fn table_name(index: usize) -> String {
    format!("BenchTable{index:04}")
}

/// Deterministic 12-column list for table `index`.
///
/// `Column00Name` and `Column01Name` exist on every table (primary key / FK
/// columns and the column referenced in the dot-column benchmark). Remaining
/// columns use deterministic domain-varied names so broad unscoped scans across
/// 60k columns exercise realistic label diversity and `push_scored` eviction.
fn table_columns(table_index: usize) -> Vec<String> {
    if table_index == 1 {
        return (0..COLUMNS_PER_TABLE)
            .map(|c| format!("Column{c:02}Name"))
            .collect();
    }

    let mut cols = Vec::with_capacity(COLUMNS_PER_TABLE);
    cols.push("Column00Name".to_string());
    cols.push("Column01Name".to_string());
    for c in 2..COLUMNS_PER_TABLE {
        let root = COLUMN_ROOTS[(table_index + c * 7) % COLUMN_ROOTS.len()];
        let mix = (table_index.wrapping_mul(2_654_435_761) ^ c.wrapping_mul(40_503)) % 10_000;
        cols.push(format!("{root}Col{c:02}_{mix:04}"));
    }
    cols
}

/// Deterministic 1–2 outbound FK target table indices for `table_index`.
///
/// `sales.BenchTable0001` (index 1) has two outbound FKs (`dbo.BenchTable0000`
/// and `hr.BenchTable0002`) and ~10 inbound FKs across a 5,000-table catalog so
/// both outbound and inbound join-suggestion paths are exercised.
fn fk_targets_for(
    table_index: usize,
    table_count: usize,
) -> Vec<(usize, &'static str, &'static str)> {
    let mut targets = Vec::with_capacity(2);
    if table_count < 2 {
        return targets;
    }

    let primary = if table_index == 0 {
        1
    } else {
        (table_index - 1) % table_count
    };
    targets.push((primary, "Column00Name", "Primary"));

    if table_index == 1 && table_count > 2 {
        targets.push((2, "Column01Name", "Secondary"));
    } else if table_index > 1 && table_index.is_multiple_of(2) {
        let secondary = if table_index.is_multiple_of(500) {
            1
        } else {
            let candidate = (table_index * 17 + 3) % table_count;
            if candidate == table_index || candidate == primary {
                (table_index + 1) % table_count
            } else {
                candidate
            }
        };
        if secondary != table_index && secondary != primary {
            targets.push((secondary, "Column01Name", "Secondary"));
        }
    }

    targets
}

/// Build a 5,000-table + 500-stored-procedure `CompletionCatalog` alongside the
/// matching `ProcedureInfo` list used by `complete_enriched_response_with`.
fn build_completion_fixture(
    table_count: usize,
    proc_count: usize,
) -> (
    CompletionCatalog,
    Vec<ProcedureInfo>,
    IntelliSenseRuleConfig,
    AcceptHistory,
) {
    let mut objects = Vec::with_capacity(table_count + proc_count);

    for i in 0..table_count {
        let foreign_keys = fk_targets_for(i, table_count)
            .into_iter()
            .map(|(target_idx, col, suffix)| FkRelation {
                column: col.to_string(),
                target_schema: schema_for(target_idx).to_string(),
                target_table: table_name(target_idx),
                target_column: "Column00Name".to_string(),
                constraint: Some(format!("FK_BenchTable{i:04}_{suffix}")),
            })
            .collect();

        objects.push(CompletionObject {
            database: Some("BenchDb".to_string()),
            schema: Some(schema_for(i).to_string()),
            name: table_name(i),
            kind: CoreObjectKind::Table,
            columns: table_columns(i),
            parameters: Vec::new(),
            foreign_keys,
        });
    }

    let mut procedures = Vec::with_capacity(proc_count);
    for i in 0..proc_count {
        let schema = schema_for(i);
        let name = format!("BenchProc{i:04}");
        let mut proc_info = ProcedureInfo::new(schema, &name);
        proc_info
            .parameters
            .push(ProcedureParameter::new("@TenantId", "int"));
        proc_info
            .parameters
            .push(ProcedureParameter::new("@FilterCode", "nvarchar(64)"));
        proc_info
            .parameters
            .push(ProcedureParameter::new("@TotalCount", "int").output());
        procedures.push(proc_info);

        objects.push(CompletionObject {
            database: Some("BenchDb".to_string()),
            schema: Some(schema.to_string()),
            name,
            kind: CoreObjectKind::StoredProcedure,
            columns: Vec::new(),
            parameters: vec![
                "@TenantId".to_string(),
                "@FilterCode".to_string(),
                "@TotalCount".to_string(),
            ],
            foreign_keys: Vec::new(),
        });
    }

    let catalog = CompletionCatalog {
        databases: vec!["BenchDb".to_string()],
        schemas: SCHEMAS.iter().map(|s| (*s).to_string()).collect(),
        objects,
        filesystem_schemas: Vec::new(),
        snippets: default_snippets(),
    };

    let rules = parse_rules(&default_config_text()).expect("default rules JSONC parses");

    let mut accept_history = AcceptHistory::default();
    for i in 0..64 {
        accept_history.record(&format!("{}.{}", schema_for(i), table_name(i)));
    }

    (catalog, procedures, rules, accept_history)
}

/// Build a deterministic ~5,000-line (~250 KB) T-SQL script composed of
/// realistic multi-statement batches (CTEs, JOINs, WHERE filters, string
/// literals, comments, DML statements, and periodic `GO` separators).
fn build_large_sql_script(blocks: usize, table_count: usize) -> String {
    // 250 blocks × 20 lines/block = 5,000 lines (~250 KB).
    let mut sql = String::with_capacity(blocks * 1_050);

    for b in 0..blocks {
        let t1 = (b * 13 + 1) % table_count;
        let t2 = (b * 17 + 2) % table_count;
        let t3 = (b * 23 + 3) % table_count;
        let s1 = schema_for(t1);
        let s2 = schema_for(t2);
        let s3 = schema_for(t3);
        let n1 = table_name(t1);
        let n2 = table_name(t2);
        let n3 = table_name(t3);

        let _ = writeln!(
            sql,
            "-- Section {b:04}: quarterly reconciliation batch for {s1}.{n1} and {s2}.{n2}"
        );
        let _ = writeln!(sql, "WITH BatchSummary{b:04} AS (");
        let _ = writeln!(
            sql,
            "    SELECT a.Column00Name AS PrimaryId, a.Column01Name AS SecondaryId,"
        );
        let _ = writeln!(
            sql,
            "           COUNT(*) AS RowTotal, MAX(b.Column00Name) AS LatestRef"
        );
        let _ = writeln!(sql, "    FROM {s1}.{n1} AS a");
        let _ = writeln!(
            sql,
            "    INNER JOIN {s2}.{n2} AS b ON b.Column00Name = a.Column01Name"
        );
        let _ = writeln!(
            sql,
            "    LEFT JOIN {s3}.{n3} AS c ON c.Column01Name = b.Column00Name"
        );
        let _ = writeln!(
            sql,
            "    WHERE a.Column00Name >= {lo} AND a.Column01Name <> 'note; SELECT ignored'",
            lo = b * 10
        );
        let _ = writeln!(sql, "    GROUP BY a.Column00Name, a.Column01Name");
        let _ = writeln!(sql, "    HAVING COUNT(*) > 0");
        let _ = writeln!(sql, ")");
        let _ = writeln!(
            sql,
            "SELECT s.PrimaryId, s.SecondaryId, s.RowTotal, s.LatestRef"
        );
        let _ = writeln!(sql, "FROM BatchSummary{b:04} AS s");
        let _ = writeln!(
            sql,
            "WHERE s.RowTotal BETWEEN 1 AND 5000 AND s.LatestRef IS NOT NULL"
        );
        let _ = writeln!(sql, "ORDER BY s.RowTotal DESC, s.PrimaryId ASC;");
        let _ = writeln!(
            sql,
            "UPDATE {s1}.{n1} SET Column01Name = Column00Name WHERE Column00Name = {id};",
            id = b + 1
        );
        let _ = writeln!(
            sql,
            "INSERT INTO {s2}.{n2} (Column00Name, Column01Name) SELECT Column00Name, Column01Name FROM {s3}.{n3} WHERE Column00Name = {id};",
            id = b + 2
        );
        let _ = writeln!(
            sql,
            "DELETE FROM {s3}.{n3} WHERE Column00Name = {id} AND Column01Name IS NULL;",
            id = b + 3
        );
        if b % 10 == 9 {
            let _ = writeln!(sql, "GO");
        } else {
            let _ = writeln!(sql, "-- End of reconciliation block {b:04}");
        }
        let _ = writeln!(sql);
    }

    sql
}

fn sql_name(text: impl Into<String>) -> SqlName {
    SqlName::new(text, Dialect::SqlServer, false)
}

fn build_table_fragments(table_count: usize, include_references: bool) -> Vec<ObjectFragment> {
    let int_type = TypeRef::parse("int", Dialect::SqlServer);
    let str_type = TypeRef::parse("nvarchar(128)", Dialect::SqlServer);
    let dec_type = TypeRef::parse("decimal(18,2)", Dialect::SqlServer);
    let dt_type = TypeRef::parse("datetime2", Dialect::SqlServer);

    (0..table_count)
        .map(|i| {
            let col_names = table_columns(i);
            let columns: Vec<ColumnDef> = col_names
                .into_iter()
                .enumerate()
                .map(|(ordinal, col)| {
                    let ty = match ordinal % 4 {
                        0 => int_type.clone(),
                        1 => str_type.clone(),
                        2 => dec_type.clone(),
                        _ => dt_type.clone(),
                    };
                    ColumnDef {
                        name: sql_name(col),
                        ty: Some(ty),
                        nullable: Some(ordinal != 0),
                        default: None,
                        identity: ordinal == 0,
                        generated: None,
                        collation: None,
                        ordinal,
                    }
                })
                .collect();

            let targets = fk_targets_for(i, table_count);
            let mut foreign_keys = Vec::with_capacity(targets.len());
            let mut references =
                Vec::with_capacity(if include_references { targets.len() } else { 0 });

            for (target_idx, col, suffix) in targets {
                let target_ref = ObjectRef::new(
                    None,
                    Some(sql_name(schema_for(target_idx))),
                    sql_name(table_name(target_idx)),
                );
                if include_references {
                    references.push(target_ref.clone());
                }
                foreign_keys.push(ForeignKeyDef {
                    name: Some(sql_name(format!("FK_BenchTable{i:04}_{suffix}"))),
                    columns: vec![sql_name(col)],
                    target: target_ref,
                    target_columns: vec![sql_name("Column00Name")],
                });
            }

            ObjectFragment {
                reference: ObjectRef::new(
                    None,
                    Some(sql_name(schema_for(i))),
                    sql_name(table_name(i)),
                ),
                kind: ObjectKind::Table,
                dialect: Dialect::SqlServer,
                body: ObjectBody::Table(TableBody {
                    columns,
                    foreign_keys,
                    ..TableBody::default()
                }),
                provenance: Provenance::Database {
                    profile: "bench".to_string(),
                },
                fidelity: Fidelity::Exact,
                references,
            }
        })
        .collect()
}

fn bench_enriched_completion(c: &mut Criterion) {
    let (catalog, procedures, rules, accept_history) = build_completion_fixture(5_000, 500);
    let base_script = build_large_sql_script(250, 5_000);
    let svc = DefaultIntellisense;
    let hints = RankingHints {
        accept_history: Some(&accept_history),
        ..RankingHints::default()
    };

    // 1. Large script ending with FROM table prefix (5,000 tables w/ FKs + 500 procs).
    let sql_from = format!("{base_script}SELECT * FROM Bench");
    let mut req_from =
        CompletionRequest::auto(&sql_from, sql_from.len(), &catalog, &procedures, &rules);
    req_from.database_type = Some(DatabaseType::SqlServer);
    c.bench_function("enriched_large_script_from_prefix", |b| {
        b.iter(|| {
            let resp = svc.complete_enriched_response_with(black_box(&req_from), black_box(hints));
            black_box((resp.should_render, resp.items.len()))
        });
    });

    // 2. Large script ending with dot-column completion behind a table alias.
    let sql_where =
        format!("{base_script}SELECT t.Column01Name FROM sales.BenchTable0001 t WHERE t.");
    let mut req_where =
        CompletionRequest::auto(&sql_where, sql_where.len(), &catalog, &procedures, &rules);
    req_where.trigger = IntelliSenseTriggerKind::Dot;
    req_where.database_type = Some(DatabaseType::SqlServer);
    c.bench_function("enriched_large_script_where_column", |b| {
        b.iter(|| {
            let resp = svc.complete_enriched_response_with(black_box(&req_where), black_box(hints));
            black_box((resp.should_render, resp.items.len()))
        });
    });

    // 3. Large script ending with bare `SELECT ` (unscoped 60k-column scan + 2,048 cap).
    let sql_select = format!("{base_script}SELECT ");
    let mut req_select =
        CompletionRequest::auto(&sql_select, sql_select.len(), &catalog, &procedures, &rules);
    req_select.database_type = Some(DatabaseType::SqlServer);
    c.bench_function("enriched_broad_empty_prefix_select", |b| {
        b.iter(|| {
            let resp =
                svc.complete_enriched_response_with(black_box(&req_select), black_box(hints));
            black_box((resp.should_render, resp.items.len()))
        });
    });

    // 4. Large script ending with `JOIN ` after a hub table with outbound + inbound FKs.
    let sql_join = format!("{base_script}SELECT * FROM sales.BenchTable0001 t JOIN ");
    let mut req_join =
        CompletionRequest::auto(&sql_join, sql_join.len(), &catalog, &procedures, &rules);
    req_join.database_type = Some(DatabaseType::SqlServer);
    c.bench_function("enriched_join_fk_suggestions", |b| {
        b.iter(|| {
            let resp = svc.complete_enriched_response_with(black_box(&req_join), black_box(hints));
            black_box((resp.should_render, resp.items.len()))
        });
    });
}

fn bench_split_statements(c: &mut Criterion) {
    let script = build_large_sql_script(250, 5_000);
    c.bench_function("split_statements_5000_lines", |b| {
        b.iter(|| {
            let slices = split_statements(black_box(&script), black_box(Dialect::SqlServer));
            black_box(slices.len())
        });
    });
}

fn bench_model_snapshot_apply(c: &mut Criterion) {
    let fragments = build_table_fragments(3_000, true);
    let removed = BTreeSet::new();

    c.bench_function("model_snapshot_apply_3000_tables_with_fks", |b| {
        b.iter_batched(
            || fragments.clone(),
            |frags| {
                let (snapshot, delta) = ModelSnapshot::empty().apply(
                    1,
                    black_box(frags),
                    black_box(&removed),
                    IncompleteRegions::default(),
                );
                black_box((snapshot.len(), delta.added.len()))
            },
            BatchSize::LargeInput,
        );
    });
}

fn bench_symbol_completion(c: &mut Criterion) {
    let fragments = build_table_fragments(5_000, false);
    let (snapshot, _) =
        ModelSnapshot::empty().apply(1, fragments, &BTreeSet::new(), IncompleteRegions::default());

    let camel_miss_sql = "SELECT * FROM ZebraOrderTotal".to_string();
    let camel_miss_req = SymbolCompletionRequest {
        cursor: camel_miss_sql.len(),
        text: camel_miss_sql,
        dialect: Dialect::SqlServer,
        default_catalog: None,
        default_namespace: Some(sql_name("dbo")),
        mode: CompletionMode::Symbol,
    };
    c.bench_function("complete_symbols_5000_tables_camel_miss", |b| {
        b.iter(|| {
            let completions = complete_symbols(black_box(&camel_miss_req), black_box(&snapshot));
            black_box((completions.items.len(), completions.truncated))
        });
    });

    let bench_prefix_sql = "SELECT * FROM BenchTable05".to_string();
    let bench_prefix_req = SymbolCompletionRequest {
        cursor: bench_prefix_sql.len(),
        text: bench_prefix_sql,
        dialect: Dialect::SqlServer,
        default_catalog: None,
        default_namespace: Some(sql_name("dbo")),
        mode: CompletionMode::Symbol,
    };
    c.bench_function("complete_symbols_5000_tables_bench_prefix", |b| {
        b.iter(|| {
            let completions = complete_symbols(black_box(&bench_prefix_req), black_box(&snapshot));
            black_box((completions.items.len(), completions.truncated))
        });
    });
}

criterion_group!(
    name = benches;
    config = Criterion::default().sample_size(20);
    targets =
        bench_enriched_completion,
        bench_split_statements,
        bench_symbol_completion
);
criterion_group!(
    name = snapshot_benches;
    config = Criterion::default().sample_size(10);
    targets = bench_model_snapshot_apply
);
criterion_main!(benches, snapshot_benches);
