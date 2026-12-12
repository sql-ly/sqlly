//! p95 latency of KQL completion on a 200-line script against a 500-table
//! schema, cold (text changed since the last request) and warm. The budget is
//! 150 ms; release builds land far below it. Print the numbers with
//! `cargo test -p sqlly-intel --release --test kql_latency -- --nocapture`.

use std::time::{Duration, Instant};

use sqlly_intel::kql::{KqlColumn, KqlCompletionOptions, KqlSchema, KqlTable, KqlType, complete};

fn schema() -> KqlSchema {
    let types = [
        KqlType::String,
        KqlType::Long,
        KqlType::DateTime,
        KqlType::Dynamic,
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

fn script() -> String {
    let mut s = String::from(
        "let threshold = 1000;\nlet big = StormEvents | where DamageProperty > threshold | project State, DamageProperty, StartTime;\n",
    );
    while s.lines().count() < 190 {
        s.push_str("StormEvents\n| where StartTime > ago(7d) // recent\n| where State has \"TEXAS\" and EventType != 'Hail'\n| extend Total = DamageProperty + DamageCrops, Day = startofday(StartTime)\n| join kind=leftouter (PopulationData | project State, Population) on State\n| summarize Damage = sum(Total), Events = count() by Day, State\n| order by Damage desc\n| take 10;\n");
    }
    s.push_str("big\n| join kind=inner (PopulationData) on State\n| extend PerCapita = todouble(DamageProperty) / Population\n| summarize avg(PerCapita) by bin(StartTime, 1d), State\n| where ");
    s
}

fn p95(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[(times.len() * 95).div_ceil(100) - 1]
}

// A wall-clock budget: it measures the machine as much as the code, and the
// build agent runs other jobs alongside debug test runs. Run it on purpose
// (`cargo test -p sqlly-intel --release --test kql_latency -- --ignored`);
// `benches/kql_completion.rs` is what tracks the timing.
#[test]
#[ignore = "wall-clock budget; run with --release -- --ignored on an idle machine"]
fn kql_completion_p95_on_a_200_line_script() {
    let schema = schema();
    let text = script();
    assert!(text.lines().count() >= 195);
    let mid = text.find("| where State has").unwrap() + "| where ".len();
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    for i in 0..60 {
        // A different text each time: the parse cache misses (typing).
        let t = format!("{text}{}", " ".repeat(i % 7 + 1));
        let start = Instant::now();
        let out = complete(&t, t.len(), KqlCompletionOptions::new(&schema));
        cold.push(start.elapsed());
        assert!(!out.items.is_empty());
        let start = Instant::now();
        let out = complete(&t, mid, KqlCompletionOptions::new(&schema));
        warm.push(start.elapsed());
        assert!(out.items.iter().any(|i| i.label == "State"));
    }
    let (cold, warm) = (p95(cold), p95(warm));
    println!("kql completion p95: cold {cold:?}, warm {warm:?}");
    assert!(cold < Duration::from_millis(150), "cold p95 {cold:?}");
    assert!(warm < Duration::from_millis(150), "warm p95 {warm:?}");
}
