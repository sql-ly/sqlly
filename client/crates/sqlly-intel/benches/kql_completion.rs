//! KQL completion, hover and lint over a 200-line script against a schema
//! the size of a busy Log Analytics workspace (500 tables, 40 columns each).
//! Run with `cargo bench -p sqlly-intel --bench kql_completion`.

use criterion::{Criterion, criterion_group, criterion_main};
use sqlly_intel::kql::{
    KqlColumn, KqlCompletionOptions, KqlSchema, KqlTable, KqlType, complete, diagnostics, hover_at,
    line_states,
};
use std::hint::black_box;

fn schema() -> KqlSchema {
    let types = [
        KqlType::String,
        KqlType::Long,
        KqlType::DateTime,
        KqlType::Dynamic,
        KqlType::Real,
    ];
    let mut tables: Vec<KqlTable> = (0..500)
        .map(|t| {
            KqlTable::new(
                format!("Table{t:03}"),
                (0..40)
                    .map(|c| KqlColumn::new(format!("Column{c:02}"), types[c % types.len()]))
                    .collect(),
            )
        })
        .collect();
    tables.push(KqlTable::new(
        "StormEvents",
        vec![
            KqlColumn::new("StartTime", KqlType::DateTime),
            KqlColumn::new("State", KqlType::String),
            KqlColumn::new("EventType", KqlType::String),
            KqlColumn::new("DamageProperty", KqlType::Long),
            KqlColumn::new("DamageCrops", KqlType::Long),
        ],
    ));
    tables.push(KqlTable::new(
        "PopulationData",
        vec![
            KqlColumn::new("State", KqlType::String),
            KqlColumn::new("Population", KqlType::Long),
        ],
    ));
    KqlSchema::new("Bench", tables)
}

pub fn script() -> String {
    let mut s = String::from(
        "let threshold = 1000;\nlet big = StormEvents | where DamageProperty > threshold | project State, DamageProperty, StartTime;\n",
    );
    while s.lines().count() < 190 {
        s.push_str("StormEvents\n| where StartTime > ago(7d) // recent\n| where State has \"TEXAS\" and EventType != 'Hail'\n| extend Total = DamageProperty + DamageCrops, Day = startofday(StartTime)\n| join kind=leftouter (PopulationData | project State, Population) on State\n| summarize Damage = sum(Total), Events = count() by Day, State\n| order by Damage desc\n| take 10;\n");
    }
    s.push_str("big\n| join kind=inner (PopulationData) on State\n| extend PerCapita = todouble(DamageProperty) / Population\n| summarize avg(PerCapita) by bin(StartTime, 1d), State\n| where ");
    s
}

fn bench(c: &mut Criterion) {
    let schema = schema();
    let text = script();
    let edited = format!("{text}P");
    c.bench_function("kql_complete_200_lines_warm", |b| {
        b.iter(|| {
            black_box(complete(
                &text,
                text.len(),
                KqlCompletionOptions::new(&schema),
            ))
        })
    });
    // Alternating texts defeat the parse cache: every call lexes and parses.
    let mut flip = false;
    c.bench_function("kql_complete_200_lines_cold", |b| {
        b.iter(|| {
            flip = !flip;
            let t = if flip { &text } else { &edited };
            black_box(complete(t, t.len(), KqlCompletionOptions::new(&schema)))
        })
    });
    let source_cursor = text.find("StormEvents").unwrap() + 3;
    c.bench_function("kql_complete_source_500_tables", |b| {
        b.iter(|| {
            black_box(complete(
                &text,
                source_cursor,
                KqlCompletionOptions::new(&schema),
            ))
        })
    });
    let hover_offset = text.rfind("PerCapita").unwrap() + 2;
    c.bench_function("kql_hover_200_lines", |b| {
        b.iter(|| black_box(hover_at(&text, hover_offset, &schema)))
    });
    c.bench_function("kql_diagnostics_200_lines", |b| {
        b.iter(|| black_box(diagnostics(&text, &schema)))
    });
    c.bench_function("kql_line_states_200_lines", |b| {
        b.iter(|| black_box(line_states(&text)))
    });
}

criterion_group!(benches, bench);
criterion_main!(benches);
