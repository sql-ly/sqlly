//! `sqlly-cli spend`: caps, the check before a run, the ledger after it, and
//! budget alerts. Reading the ledger is billed by the warehouse, so it needs
//! `--yes`.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;

use chrono::Utc;
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlly_core::ConnectionProfile;
use sqlly_services::audit_trail::AuditAction;
use sqlly_services::delivery::{Channel, DeliveryError, Message};
use sqlly_services::spend::gate::{Checked, Estimate, Reason, Unknown, Verdict};
use sqlly_services::spend::ledger::{self, Ledger, Request};
use sqlly_services::spend::settings::{DEFAULT_ALERTS, currency_code};
use sqlly_services::spend::{
    self, Budget, Decimal, NoEstimate, OverCap, Price, PriceOrigin, SpendBook, SpendRules,
    Warehouse, report, sample,
};
use tokio_util::sync::CancellationToken;

use crate::agent::connections::{load_store, resolve_connection, store_path, summary};
use crate::agent::{CliError, ExitCode, emit};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Show or change a connection's price, caps and budget.
    Rules(Box<RulesArgs>),
    /// Say what a query is expected to cost, and whether a cap stops it.
    Check {
        connection: String,
        #[command(flatten)]
        sql: SqlArgs,
    },
    /// Print the query rewritten to read a sample of its tables.
    Sample {
        connection: String,
        #[command(flatten)]
        sql: SqlArgs,
        /// Percent of each table to read (default: the connection's setting).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
        percent: Option<u32>,
    },
    /// Read what was spent from the warehouse's own records. Billed.
    Ledger {
        connection: String,
        #[command(flatten)]
        read: ReadArgs,
        /// What to add up by.
        #[arg(long, value_enum, default_value = "query")]
        by: By,
    },
    /// Read the ledger and send an alert when the month's budget passes a
    /// level that was not sent yet. Billed.
    Alert {
        connection: String,
        #[command(flatten)]
        read: ReadArgs,
        /// slack:SECRET, teams:SECRET, webhook:SECRET or
        /// email:SECRET:to@example.com. SECRET names an entry in the OS
        /// credential store.
        #[arg(long)]
        channel: Option<String>,
    },
}

#[derive(Debug, clap::Args)]
struct SqlArgs {
    /// The query. Without it or --file, it is read from standard input.
    #[arg(long, conflicts_with = "file")]
    sql: Option<String>,
    #[arg(long)]
    file: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
struct ReadArgs {
    /// Days to read, today included (UTC).
    #[arg(long, default_value_t = 31, value_parser = clap::value_parser!(u32).range(1..=180))]
    days: u32,
    /// BigQuery: only your own jobs.
    #[arg(long)]
    mine: bool,
    /// Send the statements. Without it they are only printed.
    #[arg(long)]
    yes: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum By {
    Query,
    Tab,
    User,
    Warehouse,
    Day,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OnOver {
    Ask,
    Block,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OnUnknown {
    Run,
    Ask,
}

/// Amounts are in the price's currency; `none` removes one.
#[derive(Debug, clap::Args)]
struct RulesArgs {
    connection: String,
    /// Price per TiB (BigQuery), credit (Snowflake) or DBU (Databricks).
    #[arg(long, requires = "currency", conflicts_with = "list_price")]
    price: Option<String>,
    /// Three-letter currency code of --price.
    #[arg(long, requires = "price")]
    currency: Option<String>,
    /// Region --price applies to, kept as a note.
    #[arg(long, requires = "price")]
    region: Option<String>,
    /// Use Google's published on-demand price (BigQuery in US only).
    #[arg(long)]
    list_price: bool,
    /// BigQuery capacity pricing: slots are paid for, not bytes.
    #[arg(long)]
    pays_for_slots: Option<bool>,
    /// Most one query may cost.
    #[arg(long)]
    query_cap: Option<String>,
    /// Most this computer's runs may cost in one UTC day.
    #[arg(long)]
    day_cap: Option<String>,
    #[arg(long, value_enum)]
    over_cap: Option<OnOver>,
    /// What to do when the cost cannot be known before a run.
    #[arg(long, value_enum)]
    no_estimate: Option<OnUnknown>,
    /// Budget for a calendar month (UTC).
    #[arg(long)]
    budget: Option<String>,
    /// Alert levels in percent, such as 50,80,100.
    #[arg(long, value_delimiter = ',')]
    alert_at: Vec<u64>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
    sample_percent: Option<u32>,
}

type Answer = Result<(String, Value), CliError>;

pub async fn run(args: Args, json: bool) -> ExitCode {
    let answer = match args.action {
        Action::Rules(args) => rules(*args),
        Action::Check { connection, sql } => return check(&connection, sql, json).await,
        Action::Sample {
            connection,
            sql,
            percent,
        } => sampled(&connection, sql, percent),
        Action::Ledger {
            connection,
            read,
            by,
        } => ledger(&connection, &read, by).await,
        Action::Alert {
            connection,
            read,
            channel,
        } => alert(&connection, &read, channel.as_deref()).await,
    };
    match answer {
        Ok((text, data)) => emit(json, Some(text), Ok(data)),
        Err(error) => emit(json, None, Err(error)),
    }
}

fn open(connection: &str) -> Result<(ConnectionProfile, Warehouse, SpendRules), CliError> {
    let profile = resolve_connection(&load_store(&store_path())?, connection)?;
    let warehouse = Warehouse::of(profile.database_type).ok_or_else(|| {
        CliError::usage(format!(
            "spend covers BigQuery, Snowflake and Databricks (this connection uses {})",
            profile.database_type.display_name()
        ))
    })?;
    let book = SpendBook::load().map_err(|e| CliError::io(format!("spend settings: {e}")))?;
    let rules = spend::rules_for(&book, &profile);
    Ok((profile, warehouse, rules))
}

fn text_of(args: SqlArgs) -> Result<String, CliError> {
    let text = if let Some(sql) = args.sql {
        sql
    } else if let Some(path) = args.file {
        std::fs::read_to_string(path).map_err(|e| CliError::io(e.to_string()))?
    } else if std::io::stdin().is_terminal() {
        return Err(CliError::usage(
            "provide --sql, --file, or pipe SQL on stdin",
        ));
    } else {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| CliError::io(e.to_string()))?;
        text
    };
    if text.trim().is_empty() {
        return Err(CliError::usage("the query is empty"));
    }
    Ok(text)
}

fn amount(text: &str) -> Result<Option<Decimal>, CliError> {
    if text.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    Decimal::parse(text)
        .filter(|d| !d.is_zero())
        .map(Some)
        .ok_or_else(|| CliError::usage(format!("not an amount: {text} (use 2.50, or none)")))
}

fn rules(args: RulesArgs) -> Answer {
    let (profile, warehouse, before) = open(&args.connection)?;
    let mut rules = before.clone();
    if let (Some(price), Some(currency)) = (&args.price, &args.currency) {
        let price = amount(price)?.ok_or_else(|| CliError::usage("--price needs an amount"))?;
        let currency = currency_code(currency)
            .ok_or_else(|| CliError::usage("--currency needs a code such as USD"))?;
        rules.price = Some(Price::entered(
            warehouse.unit(),
            price,
            currency,
            args.region.clone(),
            Utc::now().date_naive(),
        ));
    }
    if args.list_price {
        let location = match &profile.warehouse {
            Some(sqlly_core::WarehouseSettings::BigQuery(settings)) => settings.location.clone(),
            _ => None,
        };
        rules.price = Some(
            location
                .as_deref()
                .and_then(Price::bigquery_list)
                .ok_or_else(|| {
                    CliError::usage(
                        "the list price is known only for a BigQuery connection whose location is US; enter yours with --price",
                    )
                })?,
        );
    }
    if let Some(slots) = args.pays_for_slots {
        rules.pays_for_slots = slots;
    }
    if let Some(text) = &args.query_cap {
        rules.query_cap = amount(text)?;
    }
    if let Some(text) = &args.day_cap {
        rules.day_cap = amount(text)?;
    }
    if let Some(over) = args.over_cap {
        rules.over_cap = match over {
            OnOver::Ask => OverCap::Ask,
            OnOver::Block => OverCap::Block,
        };
    }
    if let Some(unknown) = args.no_estimate {
        rules.no_estimate = match unknown {
            OnUnknown::Run => NoEstimate::Run,
            OnUnknown::Ask => NoEstimate::Ask,
        };
    }
    if let Some(percent) = args.sample_percent {
        rules.sample_percent = percent;
    }
    if let Some(text) = &args.budget {
        rules.budget = budget(amount(text)?, rules.budget.take());
    }
    if !args.alert_at.is_empty() {
        let budget = rules
            .budget
            .as_mut()
            .ok_or_else(|| CliError::usage("--alert-at needs a --budget"))?;
        budget.alert_at = args.alert_at.clone();
    }
    if rules != before {
        SpendBook::update(profile.id.0, rules.clone()).map_err(|e| CliError::io(e.to_string()))?;
    }
    let shown = |amount: Option<Decimal>| match (amount, &rules.price) {
        (None, _) => "none".to_string(),
        (Some(amount), Some(price)) => format!("{amount} {}", price.currency),
        (Some(amount), None) => format!("{amount} (not checked: no price is set)"),
    };
    let budget = rules.budget.as_ref();
    let text = format!(
        "{}\n  price: {}\n  pays for slots: {}\n  cap per query: {}\n  cap per day on this computer: {}\n  over a cap: {}\n  cost unknown before a run: {}\n  budget per month: {}\n  sample: {}% of each table",
        profile.name,
        rules.price.as_ref().map_or("none".into(), price_text),
        if rules.pays_for_slots { "yes" } else { "no" },
        shown(rules.query_cap),
        shown(rules.day_cap),
        match rules.over_cap {
            OverCap::Ask => "ask",
            OverCap::Block => "block",
        },
        match rules.no_estimate {
            NoEstimate::Run => "run",
            NoEstimate::Ask => "ask",
        },
        shown(budget.map(|b| b.month)),
        rules.sample_percent,
    );
    Ok((
        text,
        json!({ "connection": summary(&profile), "rules": rules }),
    ))
}

/// A new amount keeps the alert levels already chosen.
fn budget(month: Option<Decimal>, before: Option<Budget>) -> Option<Budget> {
    Some(Budget {
        month: month?,
        alert_at: before.map_or_else(|| DEFAULT_ALERTS.to_vec(), |b| b.alert_at),
    })
}

fn price_text(price: &Price) -> String {
    let origin = match &price.origin {
        PriceOrigin::Entered { on } => format!("entered {on}"),
        PriceOrigin::ConnectionSettings => "from the connection settings".into(),
        PriceOrigin::Account { source, read_at } => {
            format!("read from {source} on {}", read_at.date_naive())
        }
        PriceOrigin::ListPrice { url, on } => format!("list price, {url}, {on}"),
    };
    let region = price.region.as_deref().unwrap_or("region not given");
    format!(
        "{} {} per {} ({region}; {origin})",
        price.amount,
        price.currency,
        price.per.name()
    )
}

fn estimate_text(estimate: &Estimate) -> String {
    match estimate {
        Estimate::Bytes {
            bytes,
            money,
            at_least,
        } => {
            let word = if *at_least { "at least" } else { "at most" };
            let size = format!("{} TiB ({bytes} bytes)", Decimal::tib(*bytes));
            match money {
                Some(money) => format!("{word} {money}, {size}"),
                None => format!("{word} {size}; no price is set, so there is no amount"),
            }
        }
        Estimate::Slots { bytes } => format!(
            "no amount: this connection pays for slots, not bytes{}",
            bytes.map_or(String::new(), |b| format!(" (reads up to {b} bytes)"))
        ),
        Estimate::Past {
            runs,
            unit,
            low,
            high,
            money,
            read_at,
            ..
        } => {
            let cost = money
                .as_ref()
                .map_or(String::new(), |(low, high)| format!(", {low} to {high}"));
            format!(
                "no estimate before a run. {runs} earlier runs of this text used {low} to {high} {}{cost} (ledger read {})",
                unit.name(),
                read_at.date_naive()
            )
        }
        Estimate::None(why) => format!("no estimate: {}", unknown_text(why)),
    }
}

fn unknown_text(why: &Unknown) -> String {
    match why {
        Unknown::CheckFailed(error) => format!("the check failed: {error}"),
        Unknown::Rejected(error) => format!("the service rejects this query: {error}"),
        Unknown::NoHistory { read_at, days } => format!(
            "no run of this text in the {days} days read on {}",
            read_at.date_naive()
        ),
        Unknown::LedgerNeverRead => {
            "this service gives none, and the ledger was not read on this computer yet".into()
        }
        Unknown::ZeroReported => {
            "BigQuery reports 0 bytes, which it does for free metadata reads and for tables with row-level security alike".into()
        }
        Unknown::NoFigure => "the service gave no figure".into(),
        Unknown::NotCovered(kind) => format!("a dry run does not cover the cost of {kind}"),
    }
}

fn reason_text(reason: &Reason) -> String {
    match reason {
        Reason::OverQueryCap { cap } => format!("over the cap of {cap} per query"),
        Reason::OverDayCap { cap } => {
            format!("over the cap of {cap} per day for this computer")
        }
        Reason::NotChecked => "could not be compared with the caps".into(),
    }
}

async fn check(connection: &str, sql: SqlArgs, json: bool) -> ExitCode {
    let answer = async {
        let (profile, _, rules) = open(connection)?;
        let sql = text_of(sql)?;
        let checked = spend::gate::check(&profile, &sql, &rules, &spend::data_dir(), Utc::now())
            .await
            .ok_or_else(|| CliError::internal("not a warehouse"))?;
        Ok::<_, CliError>((profile, sql, rules, checked))
    };
    let (profile, sql, rules, checked) = match answer.await {
        Ok(found) => found,
        Err(error) => return emit(json, None, Err(error)),
    };
    let Checked {
        estimate,
        today,
        verdict,
    } = &checked;
    let (word, reasons) = match verdict {
        Verdict::Allow => ("ok", &[] as &[Reason]),
        Verdict::Ask(reasons) => ("ask", &reasons[..]),
        Verdict::Block(reasons) => ("block", &reasons[..]),
    };
    let reasons: Vec<String> = reasons.iter().map(reason_text).collect();
    let spent = today
        .spent
        .as_ref()
        .map_or("nothing known".to_string(), ToString::to_string);
    let text = format!(
        "Before a run: {}\nToday (UTC) on this computer: {spent} in {} runs, {} without a known cost",
        estimate_text(estimate),
        today.runs,
        today.unknown,
    );
    let data = json!({
        "connection": summary(&profile),
        "verdict": word,
        "reasons": reasons,
        "estimate": estimate_text(estimate),
        "price": rules.price,
        "spent_today": today.spent,
        "runs_today": today.runs,
        "runs_today_without_cost": today.unknown,
    });
    if reasons.is_empty() {
        return emit(json, Some(text), Ok(data));
    }
    spend::audit(&profile, AuditAction::Refusal, Some(&sql), "spend check");
    crate::agent::emit_incomplete(
        json,
        &text,
        data,
        CliError::policy(reasons.join("; "), None),
    )
}

fn sampled(connection: &str, sql: SqlArgs, percent: Option<u32>) -> Answer {
    let (profile, warehouse, rules) = open(connection)?;
    let sql = text_of(sql)?;
    let percent = percent.unwrap_or(rules.sample_percent);
    let text = sample::rewrite(warehouse, &sql, percent).map_err(|why| {
        use sample::NoSample;
        CliError::usage(match why {
            NoSample::Engine => {
                "Databricks does not document that a sample reads less, so none is offered".into()
            }
            NoSample::NotOneSelect => "only a single SELECT can be sampled".into(),
            NoSample::AlreadySampled => "the query samples already".into(),
            NoSample::TableTwice(name) => {
                format!("{name} is read twice, and BigQuery samples a table once per query")
            }
            NoSample::InSubquery => "a table inside an IN subquery cannot be sampled".into(),
            NoSample::Source(name) => format!("{name} cannot be sampled"),
            NoSample::NoTable => "the query reads no table".into(),
        })
    })?;
    let data = json!({
        "connection": summary(&profile),
        "percent": percent,
        "sql": text,
        "note": "Totals and counts of a sample are not the real ones. A small table is read whole. Joined samples may share no rows.",
    });
    Ok((text, data))
}

/// What a read sends and what it costs, for the user to agree to.
fn plan(
    profile: &ConnectionProfile,
    warehouse: Warehouse,
    rules: &SpendRules,
    request: Request,
) -> Answer {
    let statements =
        ledger::statements(profile, rules, request).map_err(|e| CliError::usage(e.to_string()))?;
    let bill = match warehouse {
        Warehouse::BigQuery => {
            "BigQuery bills this read for the bytes of the job records, at least 10 MB each time, or uses your slots."
        }
        Warehouse::Snowflake => {
            "Snowflake bills this read as time on the connection's warehouse, which starts if it is suspended."
        }
        Warehouse::Databricks => "Databricks bills this read as time on the SQL warehouse.",
    };
    let mut text = format!("Nothing was read. {bill} Add --yes to send:\n");
    for (source, sql) in &statements {
        text.push_str(&format!("\n-- {}{}\n{sql};\n", source.view(), lag(*source)));
    }
    let data = json!({
        "planned": true,
        "billing": bill,
        "statements": statements.iter().map(|(source, sql)| json!({
            "source": source.view(),
            "lag_hours": source.lag_hours(),
            "sql": sql,
        })).collect::<Vec<_>>(),
    });
    Ok((text, data))
}

fn lag(source: ledger::Source) -> String {
    match source.lag_hours() {
        0 => " (near real time)".into(),
        hours => format!(" (up to {hours} h behind)"),
    }
}

async fn read(
    profile: &ConnectionProfile,
    rules: &SpendRules,
    request: Request,
) -> Result<Ledger, CliError> {
    sqlly_services::cloud_auth::warehouse::refuse_to_wake(profile)
        .await
        .map_err(CliError::from)?;
    let cancel = CancellationToken::new();
    let executor = sqlly_services::Services::new().queries;
    let mut ledger = ledger::read(executor, profile, rules, request, &cancel)
        .await
        .map_err(|e| CliError::sql(e.to_string()))?;
    spend::remember(&spend::data_dir(), profile, &mut ledger)
        .map_err(|e| CliError::io(format!("the ledger was read but not kept: {e}")))?;
    Ok(ledger)
}

fn request(args: &ReadArgs) -> Request {
    Request {
        days: args.days,
        mine_only: args.mine,
    }
}

async fn ledger(connection: &str, args: &ReadArgs, by: By) -> Answer {
    let (profile, warehouse, rules) = open(connection)?;
    if !args.yes {
        return plan(&profile, warehouse, &rules, request(args));
    }
    let ledger = read(&profile, &rules, request(args)).await?;
    let by = match by {
        By::Query => report::By::Query,
        By::Tab => report::By::Tab,
        By::User => report::By::User,
        By::Warehouse => report::By::Warehouse,
        By::Day => report::By::Day,
    };
    let unit = warehouse.unit().name();
    let rows = report::group(&ledger, by);
    let total = report::total(&ledger);
    let cost = |total: &report::Total| {
        total
            .cost
            .as_ref()
            .map_or("no amount".to_string(), ToString::to_string)
    };
    let mut text = format!(
        "{} days to {} (UTC): {}, {} {unit}\n",
        ledger.days,
        ledger.read_at.date_naive(),
        cost(&total),
        total.quantity,
    );
    if let Some(price) = &ledger.price {
        text.push_str(&format!("Price: {}\n", price_text(price)));
    }
    for note in notes(&ledger, &total) {
        text.push_str(&format!("Note: {note}\n"));
    }
    for row in &rows {
        text.push_str(&format!(
            "{}\t{} {unit}\t{} runs\t{}\n",
            cost(&row.total),
            row.total.quantity,
            row.total.runs,
            row.name.as_deref().unwrap_or("(not named)"),
        ));
    }
    let data = json!({
        "connection": summary(&profile),
        "read_at": ledger.read_at,
        "days": ledger.days,
        "unit": unit,
        "price": ledger.price,
        "total": total_json(&total),
        "notes": notes(&ledger, &total),
        "rows": rows.iter().map(|row| {
            let mut value = total_json(&row.total);
            value["name"] = json!(row.name);
            value
        }).collect::<Vec<_>>(),
    });
    Ok((text.trim_end().to_string(), data))
}

fn total_json(total: &report::Total) -> Value {
    json!({
        "runs": total.runs,
        "quantity": total.quantity,
        "idle": total.idle,
        "cost": total.cost,
        "without_amount": total.unpriced,
        "on_slots": total.on_slots,
    })
}

fn notes(ledger: &Ledger, total: &report::Total) -> Vec<String> {
    let mut notes: Vec<String> = ledger
        .sources
        .iter()
        .map(|s| format!("{}{}", s.view(), lag(*s)))
        .collect();
    for (source, error) in &ledger.problems {
        notes.push(format!("{} could not be read: {error}", source.view()));
    }
    if ledger.truncated() {
        notes.push(format!(
            "only the {} most expensive of {} queries are counted by query, tab and user",
            ledger.queries.len(),
            ledger.all_queries
        ));
    }
    if ledger.warehouses_cut {
        notes.push("only the newest warehouse days are counted: the read was cut short".into());
    }
    if ledger
        .sources
        .contains(&ledger::Source::SnowflakeWarehouses)
    {
        notes.push(
            "credits are as used; Snowflake may bill less for cloud services than shown here"
                .into(),
        );
    }
    if ledger.shares_are_ours() {
        notes.push(
            "Databricks bills warehouse time: a query's figure is its share of the day by task time, idle time included".into(),
        );
    }
    if total.unpriced > 0 {
        notes.push(format!("{} entries have no amount", total.unpriced));
    }
    if total.on_slots > 0 {
        notes.push(format!(
            "{} queries ran on reserved slots, which have no price per query",
            total.on_slots
        ));
    }
    notes
}

fn channel(text: &str) -> Result<Channel, CliError> {
    let wrong = || {
        CliError::usage(
            "--channel takes slack:SECRET, teams:SECRET, webhook:SECRET or email:SECRET:to@example.com",
        )
    };
    let (kind, rest) = text.split_once(':').ok_or_else(wrong)?;
    let secret = rest.to_string();
    if secret.is_empty() {
        return Err(wrong());
    }
    match kind {
        "slack" => Ok(Channel::Slack { secret }),
        "teams" => Ok(Channel::Teams { secret }),
        "webhook" => Ok(Channel::Webhook { secret }),
        "email" => {
            let (secret, to) = rest.rsplit_once(':').ok_or_else(wrong)?;
            let to: Vec<String> = to
                .split(',')
                .map(|a| a.trim().to_string())
                .filter(|a| a.contains('@'))
                .collect();
            if secret.is_empty() || to.is_empty() {
                return Err(wrong());
            }
            Ok(Channel::Email {
                secret: secret.to_string(),
                to,
            })
        }
        _ => Err(wrong()),
    }
}

async fn alert(connection: &str, args: &ReadArgs, to: Option<&str>) -> Answer {
    let (profile, warehouse, rules) = open(connection)?;
    let to = to.map(channel).transpose()?;
    let budget = rules.budget.clone().ok_or_else(|| {
        CliError::usage(
            "this connection has no budget; set one with: spend rules CONNECTION --budget AMOUNT",
        )
    })?;
    if !args.yes {
        return plan(&profile, warehouse, &rules, request(args));
    }
    let ledger = read(&profile, &rules, request(args)).await?;
    let state = report::budget_state(&ledger, &budget);
    let (Some(spent), Some(percent)) = (&state.spent, state.percent) else {
        return Err(CliError::sql(
            "this month's spend has no amount, so it cannot be compared with the budget; set a price with: spend rules CONNECTION --price",
        ));
    };
    let least = if state.at_least { "at least " } else { "" };
    let line = format!(
        "{}: {least}{spent} spent this month (UTC), {percent}% of the budget of {} {}",
        profile.name, budget.month, spent.currency
    );
    let dir = spend::data_dir();
    let io = |e: std::io::Error| CliError::io(e.to_string());
    let now = Utc::now();
    let due = match state.reached {
        Some(level) => !report::already_sent(&dir, profile.id.0, level, now).map_err(io)?,
        None => false,
    };
    let mut sent = false;
    if let (true, Some(level), Some(channel)) = (due, state.reached, &to) {
        let message = Message {
            title: format!("SQLly: {} passed {level}% of its budget", profile.name),
            markdown: line.clone(),
            ..Default::default()
        };
        match sqlly_services::delivery::deliver(channel, &message).await {
            Ok(()) => sent = true,
            // It may have arrived: do not send it twice, but say so.
            Err(error @ DeliveryError::Unknown(_)) => {
                report::mark_sent(&dir, profile.id.0, level, now).map_err(io)?;
                return Err(CliError::connection(format!(
                    "{line}. The alert may not have arrived and will not be sent again: {error}"
                )));
            }
            Err(error) => {
                return Err(CliError::connection(format!(
                    "{line}. The alert was not sent: {error}"
                )));
            }
        }
        spend::audit(&profile, AuditAction::Delivery, None, "spend budget alert");
        // Only what was sent: a check without --channel must not silence
        // the scheduled one.
        report::mark_sent(&dir, profile.id.0, level, now).map_err(io)?;
    }
    let data = json!({
        "connection": summary(&profile),
        "spent": spent,
        "at_least": state.at_least,
        "budget": budget.month,
        "percent": percent,
        "level_reached": state.reached,
        "new_alert": due,
        "sent": sent,
    });
    let text = match (due, state.reached) {
        (true, Some(level)) => format!("ALERT {level}%: {line}"),
        (false, Some(level)) => format!("{line} ({level}% was already sent this month)"),
        _ => line,
    };
    Ok((text, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_name_a_secret_and_never_hold_one() {
        assert_eq!(
            channel("slack:team-hook").unwrap(),
            Channel::Slack {
                secret: "team-hook".into()
            }
        );
        assert_eq!(
            channel("email:smtp:a@b.c, d@e.f").unwrap(),
            Channel::Email {
                secret: "smtp".into(),
                to: vec!["a@b.c".into(), "d@e.f".into()],
            }
        );
        for bad in [
            "slack",
            "slack:",
            "email:smtp",
            "email:smtp:nobody",
            "fax:x",
        ] {
            assert!(channel(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_estimate_without_a_price_says_so_and_names_no_amount() {
        let text = estimate_text(&Estimate::Bytes {
            bytes: 1 << 40,
            money: None,
            at_least: false,
        });
        assert!(text.contains("no price is set"), "{text}");
        assert!(
            estimate_text(&Estimate::None(Unknown::LedgerNeverRead)).starts_with("no estimate")
        );
    }

    #[test]
    fn a_new_budget_amount_keeps_the_alert_levels() {
        let first = budget(Some(Decimal::ONE), None).unwrap();
        assert_eq!(first.alert_at, DEFAULT_ALERTS);
        let own = Budget {
            alert_at: vec![90],
            ..first
        };
        let changed = budget(Some(Decimal::whole(2)), Some(own.clone())).unwrap();
        assert_eq!(
            (changed.month, changed.alert_at),
            (Decimal::whole(2), vec![90])
        );
        assert_eq!(budget(None, Some(own)), None);
    }

    #[test]
    fn a_price_names_its_origin() {
        let text = price_text(&Price::bigquery_list("US").unwrap());
        assert!(text.contains("list price, https://"), "{text}");
        assert!(text.contains("USD per TiB (US;"), "{text}");
    }
}
