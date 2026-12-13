use criterion::{Criterion, criterion_group, criterion_main};
use sqlly_lang::kql::format::format_kql;
use sqlly_lang::sqlformat::{
    CaseExpressionStyle, IdentifierQuoting, InListStyle, KeywordCase, KeywordGroupCasing,
    SelectListStyle, SqlDialect, SqlFormattingPreferences, format_sql, format_sql_report, minify,
};
use sqlly_lang::sqlmodel::Dialect;
use std::fmt::Write as _;
use std::hint::black_box;

/// Generates ~300 mixed PostgreSQL SELECT/JOIN/CTE/DDL/DML statements (~100 KB).
fn generate_postgres_script(rounds: usize) -> String {
    let mut sql = String::with_capacity(rounds * 2200);
    for i in 0..rounds {
        let region = match i % 4 {
            0 => "us-east-1",
            1 => "eu-west-1",
            2 => "ap-south-1",
            _ => "us-west-2",
        };
        let status = if i % 2 == 0 { "active" } else { "pending" };
        // 1. CTE + multi-join + window + CASE + GROUP BY / HAVING / ORDER BY / LIMIT
        let _ = writeln!(
            sql,
            "with recent_orders_{i:03} as (select o.order_id, o.customer_id, o.total_amount::numeric(12,2) as total_amount, o.created_at from sales.orders_{i:03} o where o.status = '{status}' and o.region = '{region}' and o.created_at >= now() - interval '30 days') select c.customer_id, c.company_name, count(r.order_id) as order_count, coalesce(sum(r.total_amount), 0) as gross_rev, case when sum(r.total_amount) > 10000 then 'enterprise' when sum(r.total_amount) > 2500 then 'growth' else 'starter' end as tier, row_number() over (partition by c.country_code order by sum(r.total_amount) desc) as rn from crm.customers c left join recent_orders_{i:03} r on r.customer_id = c.customer_id inner join ref.countries co on co.code = c.country_code where c.email ilike '%@example.com' and (c.is_verified = true or c.credit_limit >= 5000) group by c.customer_id, c.company_name, c.country_code having count(r.order_id) >= 1 order by gross_rev desc, c.company_name asc limit 50;"
        );
        // 2. DDL CREATE TABLE
        let _ = writeln!(
            sql,
            "create table if not exists sales.orders_{i:03} (order_id bigint generated always as identity primary key, customer_id bigint not null references crm.customers(customer_id), region varchar(32) not null default '{region}', status varchar(24) not null default 'pending', total_amount numeric(12,2) not null check (total_amount >= 0), metadata jsonb not null default '{{}}'::jsonb, created_at timestamptz not null default now(), updated_at timestamptz);"
        );
        // 3. DML INSERT ... ON CONFLICT ... RETURNING
        let _ = writeln!(
            sql,
            "insert into sales.orders_{i:03} (customer_id, region, status, total_amount, metadata) values ({}, '{region}', '{status}', {}.50, '{{\"source\":\"api\",\"batch\":{i}}}'::jsonb), ({}, '{region}', 'active', {}.25, '{{\"source\":\"web\",\"batch\":{i}}}'::jsonb) on conflict (order_id) do update set status = excluded.status, total_amount = excluded.total_amount, updated_at = now() returning order_id, created_at;",
            1000 + i * 2,
            150 + (i * 7) % 900,
            1001 + i * 2,
            275 + (i * 11) % 900,
        );
        // 4. DML UPDATE ... FROM
        let _ = writeln!(
            sql,
            "update sales.orders_{i:03} o set status = 'settled', updated_at = now() from billing.settlements s where s.order_id = o.order_id and s.settled_at is not null and o.status = 'pending' and o.total_amount > 0;"
        );
        // 5. DML DELETE ... WHERE EXISTS
        let _ = writeln!(
            sql,
            "delete from sales.orders_{i:03} o where o.status = 'cancelled' and exists (select 1 from billing.refunds rf where rf.order_id = o.order_id and rf.completed = true);"
        );
        // 6. Set operation query (UNION ALL)
        let _ = writeln!(
            sql,
            "select o.order_id, o.customer_id, 'primary' as ledger_src, o.total_amount from sales.orders_{i:03} o where o.region = '{region}' union all select a.order_id, a.customer_id, 'archive' as ledger_src, a.total_amount from archive.orders_{i:03} a where a.region = '{region}' order by order_id desc;"
        );
    }
    sql
}

/// Generates a ~600-line T-SQL CREATE PROCEDURE with BEGIN/END, IF/ELSE,
/// DECLARE, SET, WITH (NOLOCK), GRANT, and no semicolons.
fn generate_tsql_stored_proc() -> String {
    let mut sql = String::with_capacity(28 * 1024);
    sql.push_str(
        "CREATE PROCEDURE dbo.usp_ReconcileTenantLedgers\n\
         @TenantId INT,\n\
         @CutoffDate DATETIME2,\n\
         @BatchLimit INT = 5000,\n\
         @DryRun BIT = 0\n\
         AS\n\
         BEGIN\n\
         SET NOCOUNT ON\n\
         DECLARE @ProcessedCount INT = 0\n\
         DECLARE @ErrorCount INT = 0\n\
         DECLARE @TotalDelta DECIMAL(18, 4) = 0\n\
         DECLARE @RunStartedAt DATETIME2 = SYSUTCDATETIME()\n\
         DECLARE @CurrentBatchId UNIQUEIDENTIFIER = NEWID()\n",
    );

    // 24 blocks * ~24 lines = ~576 lines, plus header/footer = ~600 lines.
    for step in 0..24 {
        let _ = write!(
            sql,
            "DECLARE @StepRows_{step:02} INT = 0\n\
             DECLARE @StepDelta_{step:02} DECIMAL(18, 4) = 0\n\
             SET @StepRows_{step:02} = 0\n\
             SELECT @StepRows_{step:02} = COUNT(*), @StepDelta_{step:02} = ISNULL(SUM(le.NetAmount - le.PostedAmount), 0)\n\
             FROM dbo.LedgerEntries le WITH (NOLOCK)\n\
             INNER JOIN dbo.Accounts a WITH (NOLOCK) ON a.AccountId = le.AccountId AND a.TenantId = @TenantId\n\
             LEFT JOIN dbo.CurrencyRates cr WITH (NOLOCK) ON cr.CurrencyCode = a.CurrencyCode AND cr.EffectiveDate = CAST(@CutoffDate AS DATE)\n\
             WHERE le.TenantId = @TenantId\n\
             AND le.PartitionBucket = {step}\n\
             AND le.PostedAt <= @CutoffDate\n\
             AND le.ReconciledFlag = 0\n\
             IF @StepRows_{step:02} > 0 AND @DryRun = 0\n\
             BEGIN\n\
             UPDATE TOP (@BatchLimit) s\n\
             SET s.LastReconciledAt = @RunStartedAt, s.VarianceAmount = s.VarianceAmount + @StepDelta_{step:02}, s.BatchId = @CurrentBatchId\n\
             FROM dbo.LedgerSummary s WITH (ROWLOCK)\n\
             INNER JOIN dbo.Accounts a WITH (NOLOCK) ON a.AccountId = s.AccountId\n\
             WHERE a.TenantId = @TenantId AND s.PartitionBucket = {step}\n\
             SET @ProcessedCount = @ProcessedCount + @StepRows_{step:02}\n\
             SET @TotalDelta = @TotalDelta + @StepDelta_{step:02}\n\
             END\n\
             ELSE\n\
             BEGIN\n\
             INSERT INTO dbo.ReconcileSkipped (BatchId, TenantId, PartitionBucket, CandidateRows, LoggedAt)\n\
             VALUES (@CurrentBatchId, @TenantId, {step}, @StepRows_{step:02}, @RunStartedAt)\n\
             END\n"
        );
    }

    sql.push_str(
        "IF @ErrorCount > 0\n\
         BEGIN\n\
         RAISERROR('Reconciliation completed with %d warnings', 10, 1, @ErrorCount)\n\
         END\n\
         SELECT @ProcessedCount AS ProcessedCount, @ErrorCount AS ErrorCount, @TotalDelta AS TotalDelta, @RunStartedAt AS RunStartedAt\n\
         END\n\
         GO\n\
         GRANT EXECUTE ON dbo.usp_ReconcileTenantLedgers TO [svc_reconciler]\n\
         GRANT VIEW DEFINITION ON dbo.usp_ReconcileTenantLedgers TO [ops_reader]\n",
    );
    sql
}

/// Generates a 60-deep nested CASE WHEN ... THEN ... ELSE ... END expression.
fn generate_nested_case(depth: usize) -> String {
    let mut sql = String::with_capacity(depth * 64 + 128);
    sql.push_str("select account_id, ");
    for i in 0..depth {
        let threshold = (depth - i) * 10;
        let _ = write!(
            sql,
            "case when metric_{i:02} >= {threshold} then 'band_{i:02}' else "
        );
    }
    sql.push_str("'band_fallback'");
    for _ in 0..depth {
        sql.push_str(" end");
    }
    sql.push_str(" as resolved_band, updated_at from analytics.account_scores where active = 1;");
    sql
}

/// Generates 40-deep nested subqueries wrapped with CTEs.
/// Uses `IN (k, (SELECT ...))` at every level so `emit_in_list` calls
/// `measure_nodes` -> `render_compact_within(..., max_line())` on the entire
/// remaining subtree, exposing the `max_line_length = 0` (`usize::MAX`) bypass.
fn generate_nested_subqueries(depth: usize) -> String {
    let mut sql = String::with_capacity(depth * 110 + 512);
    sql.push_str(
        "with seed_events as (select id, tenant_id, amount from billing.events where status = 'posted'), \
         active_tenants as (select tenant_id, tier from crm.tenants where is_active = true) ",
    );
    for i in 0..depth {
        let _ = write!(
            sql,
            "select s{i:02}.id from billing.stage_{i:02} s{i:02} where s{i:02}.tenant_id in ({i}, ("
        );
    }
    sql.push_str(
        "select e.tenant_id from seed_events e inner join active_tenants t on t.tenant_id = e.tenant_id where e.amount > 100",
    );
    for _ in 0..depth {
        sql.push_str("))");
    }
    sql.push(';');
    sql
}

/// Generates a 150-column SELECT with a 2,500-element IN list.
fn generate_long_in_list_and_select(col_count: usize, in_count: usize) -> String {
    let mut sql = String::with_capacity(col_count * 16 + in_count * 7 + 128);
    sql.push_str("select ");
    for c in 1..=col_count {
        if c > 1 {
            sql.push_str(", ");
        }
        let _ = write!(sql, "t.col_{c:03}");
    }
    sql.push_str(" from reporting.wide_lookup t where t.id in (");
    for n in 1..=in_count {
        if n > 1 {
            sql.push_str(", ");
        }
        let _ = write!(sql, "{n}");
    }
    sql.push_str(") and t.is_deleted = 0 order by t.col_001;");
    sql
}

/// Generates `INSERT INTO dbo.Metrics VALUES (...)` with 800 rows of 8 columns.
fn generate_values_insert(row_count: usize) -> String {
    let mut sql = String::with_capacity(row_count * 96 + 160);
    sql.push_str(
        "INSERT INTO dbo.Metrics (MetricId, TenantCode, Region, MetricName, SampleValue, Threshold, StatusFlag, RecordedAt)\nVALUES\n",
    );
    for i in 0..row_count {
        let tenant = match i % 5 {
            0 => "acme",
            1 => "globex_corp",
            2 => "initech",
            3 => "umbrella_holdings",
            _ => "soylent",
        };
        let region = match i % 4 {
            0 => "us-east",
            1 => "eu-central-1",
            2 => "ap-northeast-1",
            _ => "us-west-2",
        };
        let metric = match i % 6 {
            0 => "cpu_pct",
            1 => "mem_used_mb",
            2 => "disk_iops",
            3 => "net_rx_bytes_per_sec",
            4 => "p99_latency_ms",
            _ => "queue_depth",
        };
        let val = (i as f64) * 1.25 + 0.5;
        let thresh = 100.0 + ((i % 7) as f64) * 50.0;
        let flag = i % 2;
        let hour = i % 24;
        let minute = (i * 7) % 60;
        let sep = if i + 1 == row_count { ";" } else { "," };
        let _ = writeln!(
            sql,
            "({}, '{tenant}', '{region}', '{metric}', {val:.2}, {thresh:.2}, {flag}, '2026-03-15T{hour:02}:{minute:02}:00Z'){sep}",
            i + 1
        );
    }
    sql
}

/// Generates ~150 mixed statements exercising all keyword groups (DDL, DML,
/// clauses, functions, data types, joins, set ops, operators, transactions).
fn generate_group_casing_script(rounds: usize) -> String {
    let mut sql = String::with_capacity(rounds * 1100);
    for i in 0..rounds {
        // 1. Transaction + DML + functions + operators
        let _ = writeln!(
            sql,
            "begin transaction; insert into app.events_{i:03} (event_id, payload_len, created_at) values ({}, coalesce(length('evt_{i:03}'), 0), current_timestamp); commit;",
            i + 1
        );
        // 2. DDL with multiple data types
        let _ = writeln!(
            sql,
            "create table app.events_{i:03} (event_id bigint not null, title varchar(200), score decimal(10, 2), active boolean default true, created_at timestamp);"
        );
        // 3. SELECT + JOIN + UNION + functions + operators
        let _ = writeln!(
            sql,
            "select e.event_id, upper(e.title) as title_upper, count(*) as total_cnt from app.events_{i:03} e inner join app.owners o on o.owner_id = e.event_id where e.active = true and e.score between 10 and 99 group by e.event_id, e.title union all select a.event_id, lower(a.title), 1 from archive.events_{i:03} a left join app.owners o on o.owner_id = a.event_id where a.score is not null order by event_id;"
        );
    }
    sql
}

/// Generates ~300 consecutive `--` comment lines plus block comments
/// interspersed with queries.
fn generate_comment_heavy_script() -> String {
    let mut sql = String::with_capacity(48 * 1024);
    for i in 0..300 {
        let _ = writeln!(
            sql,
            "-- Section header line {i:03}: migration notes, ownership metadata, and audit trail reference #TICKET-{:05}",
            10000 + i
        );
    }
    sql.push('\n');
    for i in 0..30 {
        let _ = writeln!(
            sql,
            "/*\n * Query block {i:02}\n * Computes rolling aggregates for partition {i:02}.\n * Reviewed by data-platform team; safe to re-run.\n */"
        );
        let _ = writeln!(
            sql,
            "-- Pre-query rationale {i:02}a: filter archived records first\n\
             -- Pre-query rationale {i:02}b: index idx_events_part_{i:02} covers (tenant_id, created_at)\n\
             select /*+ INDEX(e idx_events_part_{i:02}) */ e.tenant_id, -- owning tenant\n\
             count(*) as event_count, /* total rows */ sum(e.amount) as total_amount -- gross sum\n\
             from analytics.events_{i:02} e\n\
             where e.created_at >= '2026-01-01' -- quarter start\n\
             and e.status <> 'void' /* exclude reversed entries */\n\
             group by e.tenant_id\n\
             order by total_amount desc;\n"
        );
    }
    sql
}

/// Generates a ~150 KB SQL script with comments, directives, and queries for `minify`.
fn generate_minify_script() -> String {
    let mut sql = String::with_capacity(160 * 1024);
    for i in 0..102 {
        let _ = writeln!(
            sql,
            "-- sqlly name {}: Batch summary {i:02}\n\
             -- Ordinary comment that minify should strip cleanly from statement {i:02}\n\
             /* Multi-line documentation comment\n\
                spanning several lines before query {i:02} */",
            i + 1
        );
        let _ = writeln!(
            sql,
            "WITH   filtered_{i:02}   AS (\n\
                SELECT   o.order_id ,\n\
                         o.customer_id ,\n\
                         o.total_amount ,\n\
                         o.currency_code\n\
                FROM     sales.orders_{i:02}   o\n\
                WHERE    o.status   IN ( 'paid' , 'settled' , 'shipped' )\n\
                  AND    o.total_amount   >=   25.00\n\
                  AND    o.notes   <>   'do   not   collapse   spaces'\n\
            )\n\
            SELECT   /*+ INDEX(c idx_cust_region) */  c.customer_id ,\n\
                     c.display_name ,\n\
                     COUNT( f.order_id )   AS   order_cnt ,\n\
                     SUM( f.total_amount )   AS   gross_total\n\
            FROM     crm.customers   c\n\
            INNER JOIN   filtered_{i:02}   f\n\
                    ON   f.customer_id   =   c.customer_id\n\
            WHERE    c.region   =   'us-east-1'\n\
            GROUP BY c.customer_id , c.display_name\n\
            HAVING   COUNT( f.order_id )   >   1\n\
            ORDER BY gross_total   DESC ;\n\
            \n\
            INSERT INTO   reporting.daily_totals_{i:02} ( customer_id , order_cnt , gross_total , label )\n\
            VALUES ( 1001 , 4 , 1250.50 , 'priority   account' ) ,\n\
                   ( 1002 , 7 , 3890.00 , 'enterprise   tier' ) ,\n\
                   ( 1003 , 2 ,  410.75 , 'standard   tier' ) ;\n\
            \n\
            UPDATE   sales.orders_{i:02}\n\
               SET   archived   =   true ,\n\
                     updated_at =   NOW()\n\
             WHERE   status     =   'settled'\n\
               AND   created_at <   '2025-01-01' ;\n"
        );
    }
    sql
}

/// Generates ~100 multi-stage KQL pipelines with comment banners and `dynamic(...)` literals.
fn generate_kql_script(pipeline_count: usize) -> String {
    let mut kql = String::with_capacity(pipeline_count * 720);
    for i in 0..pipeline_count {
        let service = match i % 4 {
            0 => "checkout-api",
            1 => "billing-worker",
            2 => "search-gateway",
            _ => "auth-service",
        };
        let env = if i % 2 == 0 { "prod" } else { "staging" };
        let _ = writeln!(
            kql,
            "// ============================================================================\n\
             // Pipeline {i:03}: Latency and error breakdown for {service} ({env})\n\
             // ============================================================================\n\
             let cfg_{i:03} = dynamic({{\"service\":\"{service}\",\"env\":\"{env}\",\"thresholds\":[100,250,500],\"tags\":{{\"team\":\"platform\",\"tier\":{}}}}});\n\
             let codes_{i:03} = dynamic([500, 502, 503, 504]);\n\
             ServiceTelemetry | where Timestamp >= ago(24h) and Environment == \"{env}\" and ServiceName == \"{service}\" | where StatusCode in (codes_{i:03}) or DurationMs > 250 | extend Bucket = bin(Timestamp, 5m), IsTimeout = DurationMs > 5000, RegionTag = strcat(Region, \"-\", Cluster) | join kind=leftouter (ServiceDeployments | where Timestamp >= ago(48h) | project ServiceName, BuildVersion, CommitSha) on ServiceName | summarize RequestCount = count(), ErrorCount = countif(StatusCode >= 500), P95Latency = percentile(DurationMs, 95), SamplePayload = take_any(cfg_{i:03}) by Bucket, RegionTag, BuildVersion | extend ErrorRate = todouble(ErrorCount) / todouble(RequestCount) | top 25 by ErrorRate desc, P95Latency desc | project Bucket, RegionTag, BuildVersion, RequestCount, ErrorRate, P95Latency;\n",
            (i % 3) + 1
        );
    }
    kql
}

fn bench_sql_large_script_postgres(c: &mut Criterion) {
    let sql = generate_postgres_script(50);
    let prefs = SqlFormattingPreferences {
        dialect: SqlDialect::Postgresql,
        ..SqlFormattingPreferences::default()
    };
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_large_script_postgres declined: {:?}",
        report.declined
    );

    c.bench_function("sql_large_script_postgres", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_autodetect_postgres(c: &mut Criterion) {
    let sql = generate_postgres_script(50);
    let prefs = SqlFormattingPreferences {
        dialect: SqlDialect::AutoDetect,
        ..SqlFormattingPreferences::default()
    };
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_autodetect_postgres declined: {:?}",
        report.declined
    );

    c.bench_function("sql_autodetect_postgres", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_tsql_stored_proc(c: &mut Criterion) {
    let sql = generate_tsql_stored_proc();
    assert!(
        !sql.contains(';'),
        "T-SQL proc workload must have no semicolons"
    );
    let prefs = SqlFormattingPreferences {
        dialect: SqlDialect::Tsql,
        ..SqlFormattingPreferences::default()
    };
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_tsql_stored_proc declined: {:?}",
        report.declined
    );

    c.bench_function("sql_tsql_stored_proc", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_nested_case_stacked(c: &mut Criterion) {
    let sql = generate_nested_case(60);
    let prefs = SqlFormattingPreferences {
        case_expression_style: CaseExpressionStyle::Stacked,
        ..SqlFormattingPreferences::default()
    };
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_nested_case_stacked declined: {:?}",
        report.declined
    );

    c.bench_function("sql_nested_case_stacked", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_nested_subqueries_max_line_zero(c: &mut Criterion) {
    let sql = generate_nested_subqueries(40);
    let prefs = SqlFormattingPreferences {
        dialect: SqlDialect::Postgresql,
        max_line_length_raw: 0,
        ..SqlFormattingPreferences::default()
    };
    assert_eq!(prefs.max_line_length(), 0);
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_nested_subqueries_max_line_zero declined: {:?}",
        report.declined
    );

    c.bench_function("sql_nested_subqueries_max_line_zero", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_long_in_list_wrap(c: &mut Criterion) {
    let sql = generate_long_in_list_and_select(150, 2500);
    let prefs = SqlFormattingPreferences {
        dialect: SqlDialect::Postgresql,
        in_list_style: InListStyle::Wrap,
        select_column_layout: SelectListStyle::OneLineWhenShort,
        ..SqlFormattingPreferences::default()
    };
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_long_in_list_wrap declined: {:?}",
        report.declined
    );

    c.bench_function("sql_long_in_list_wrap", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_values_aligned(c: &mut Criterion) {
    let sql = generate_values_insert(800);
    let prefs = SqlFormattingPreferences {
        dialect: SqlDialect::Tsql,
        align_values_rows: true,
        ..SqlFormattingPreferences::default()
    };
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_values_aligned declined: {:?}",
        report.declined
    );

    c.bench_function("sql_values_aligned", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_always_quote_group_casing(c: &mut Criterion) {
    // 30 rounds * 5 statements (begin, insert, commit, create table, select) = 150 statements
    let sql = generate_group_casing_script(30);
    let prefs = SqlFormattingPreferences {
        dialect: SqlDialect::AutoDetect,
        identifier_quoting: IdentifierQuoting::AlwaysQuote,
        keyword_group_casing: KeywordGroupCasing {
            enabled: true,
            data_types: KeywordCase::Lowercase,
            functions: KeywordCase::TitleCase,
            keywords: KeywordCase::Uppercase,
            clauses: KeywordCase::Uppercase,
            operators: KeywordCase::Lowercase,
            joins: KeywordCase::Uppercase,
            set_operations: KeywordCase::Uppercase,
            dml: KeywordCase::Uppercase,
            ddl: KeywordCase::TitleCase,
            transaction: KeywordCase::Uppercase,
        },
        ..SqlFormattingPreferences::default()
    };
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_always_quote_group_casing declined: {:?}",
        report.declined
    );

    c.bench_function("sql_always_quote_group_casing", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_comment_heavy(c: &mut Criterion) {
    let sql = generate_comment_heavy_script();
    let prefs = SqlFormattingPreferences {
        dialect: SqlDialect::Postgresql,
        ..SqlFormattingPreferences::default()
    };
    let report = format_sql_report(&sql, &prefs, None);
    assert!(
        report.declined.is_none(),
        "sql_comment_heavy declined: {:?}",
        report.declined
    );

    c.bench_function("sql_comment_heavy", |b| {
        b.iter(|| {
            let out = format_sql(black_box(sql.as_str()), black_box(&prefs), None);
            black_box(out.len())
        })
    });
}

fn bench_sql_minify_large(c: &mut Criterion) {
    let sql = generate_minify_script();
    let sample = minify(&sql, Dialect::Postgres);
    assert!(
        sample.len() < sql.len(),
        "sql_minify_large did not minify input"
    );

    c.bench_function("sql_minify_large", |b| {
        b.iter(|| {
            let out = minify(black_box(sql.as_str()), Dialect::Postgres);
            black_box(out.len())
        })
    });
}

fn bench_kql_large_script(c: &mut Criterion) {
    let kql = generate_kql_script(100);
    let sample = format_kql(&kql);
    assert!(
        sample.is_ok(),
        "kql_large_script failed to format: {:?}",
        sample.err()
    );

    c.bench_function("kql_large_script", |b| {
        b.iter(|| {
            let out = format_kql(black_box(kql.as_str())).unwrap();
            black_box(out.len())
        })
    });
}

criterion_group!(
    benches,
    bench_sql_large_script_postgres,
    bench_sql_autodetect_postgres,
    bench_sql_tsql_stored_proc,
    bench_sql_nested_case_stacked,
    bench_sql_nested_subqueries_max_line_zero,
    bench_sql_long_in_list_wrap,
    bench_sql_values_aligned,
    bench_sql_always_quote_group_casing,
    bench_sql_comment_heavy,
    bench_sql_minify_large,
    bench_kql_large_script
);
criterion_main!(benches);
