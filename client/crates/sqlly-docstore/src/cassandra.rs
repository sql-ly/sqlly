//! Apache Cassandra and ScyllaDB over the CQL native protocol.
//!
//! A statement is CQL. One run reads one page of the server's own paging.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::errors::{
    DbError, ExecutionError, NewSessionError, RequestAttemptError, TranslationError,
};
use scylla::policies::address_translator::{AddressTranslator, UntranslatedPeer};
use scylla::policies::retry::FallthroughRetryPolicy;
use scylla::response::query_result::QueryResult;
use scylla::response::{PagingState, PagingStateResponse};
use scylla::statement::unprepared::Statement;
use scylla::value::{CqlValue, Row};
use serde_json::{Map, Value, json};
use sqlly_core::{ConnectionProfile, TlsMode};
use sqlly_engines::ssh::TunnelManager;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::shared::{
    Lexer, Secret, Token, calls_any, gate, number_value, single_select, until_cancelled,
};
use crate::{Container, DocStore, Effect, Page, StoreError};

const PORT: u16 = 9042;
const MAX_PAGE: usize = 5000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const LEXER: Lexer = Lexer {
    backslash: false,
    slash_comments: true,
    dollar_quotes: true,
};
const WRITE_WORDS: [&str; 5] = ["BATCH", "DELETE", "INSERT", "TRUNCATE", "UPDATE"];

/// Open the store behind `profile`. Nothing is sent yet.
pub fn open(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<Box<dyn DocStore>, StoreError> {
    let mut profile = profile.clone();
    let server = profile.server.trim().to_string();
    if server.is_empty() || server.contains(['/', '@']) {
        return Err(StoreError::Failed(
            "enter the host name or address of one node".into(),
        ));
    }
    profile.server = server;
    if profile.port == 0 {
        profile.port = PORT;
    }
    let user = profile
        .authentication
        .username()
        .map(str::trim)
        .filter(|user| !user.is_empty())
        .map(str::to_string);
    Ok(Box::new(Cassandra {
        user,
        // As typed: a space may belong to a password.
        password: password.filter(|text| !text.is_empty()).map(Secret::new),
        profile,
        sessions: Mutex::new(HashMap::new()),
    }))
}

/// The statement that reads the first page of a table.
pub fn browse_statement(parent: Option<&str>, name: &str) -> String {
    match parent {
        Some(keyspace) => format!("SELECT * FROM {}.{}", quoted(keyspace), quoted(name)),
        None => format!("SELECT * FROM {}", quoted(name)),
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `SELECT` and the statements that only describe the cluster.
fn effect_of(statement: &str) -> Effect {
    if single_select(LEXER, statement, &WRITE_WORDS).is_some() {
        return Effect::Read;
    }
    let Some(mut tokens) = LEXER.tokens(statement) else {
        return Effect::Write;
    };
    while tokens.last() == Some(&Token::Symbol(';')) {
        tokens.pop();
    }
    let describes = matches!(
        tokens.first(),
        Some(Token::Word(word)) if matches!(word.as_str(), "DESC" | "DESCRIBE" | "LIST")
    );
    if describes && !tokens.contains(&Token::Symbol(';')) {
        Effect::Read
    } else {
        Effect::Write
    }
}

/// A total over a whole table reads every partition on every node, although
/// it returns one row. It must say `ALLOW FILTERING`, CQL's own words for that.
fn check_full_scan(statement: &str) -> Result<(), StoreError> {
    let Some(tokens) = single_select(LEXER, statement, &[]) else {
        return Ok(());
    };
    let word = |text: &str| tokens.contains(&Token::Word(text.into()));
    if calls_any(&tokens, &["AVG", "COUNT", "MAX", "MIN", "SUM"])
        && !word("WHERE")
        && !word("FILTERING")
    {
        return Err(StoreError::NotAllowed(
            "this total reads the whole table; name a partition in WHERE, or add ALLOW FILTERING to run it anyway"
                .into(),
        ));
    }
    Ok(())
}

/// Signed big-endian bytes as decimal digits.
fn integer_digits(bytes: &[u8]) -> String {
    let negative = bytes.first().is_some_and(|first| first & 0x80 != 0);
    let mut magnitude = bytes.to_vec();
    if negative {
        let mut carry = true;
        for byte in magnitude.iter_mut().rev() {
            let (value, over) = (!*byte).overflowing_add(u8::from(carry));
            *byte = value;
            carry = over;
        }
    }
    // Base one billion, least significant first.
    let mut groups: Vec<u32> = vec![0];
    for byte in magnitude {
        let mut carry = u64::from(byte);
        for group in &mut groups {
            let value = u64::from(*group) * 256 + carry;
            *group = (value % 1_000_000_000) as u32;
            carry = value / 1_000_000_000;
        }
        if carry > 0 {
            groups.push(carry as u32);
        }
    }
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    for (index, group) in groups.iter().rev().enumerate() {
        if index == 0 {
            out.push_str(&group.to_string());
        } else {
            out.push_str(&format!("{group:09}"));
        }
    }
    out
}

/// `unscaled / 10^scale`, written out unless that needs a long run of zeros.
fn decimal_text(unscaled: &str, scale: i32) -> String {
    let (sign, digits) = match unscaled.strip_prefix('-') {
        Some(digits) => ("-", digits),
        None => ("", unscaled),
    };
    let Ok(places) = usize::try_from(scale) else {
        return format!("{unscaled}e{}", -i64::from(scale));
    };
    if places == 0 {
        return unscaled.to_string();
    }
    if places > digits.len() + 30 {
        return format!("{unscaled}e-{places}");
    }
    let padded = format!("{digits:0>width$}", width = places + 1);
    let (whole, fraction) = padded.split_at(padded.len() - places);
    format!("{sign}{whole}.{fraction}")
}

fn float_value(text: String, finite: bool) -> Value {
    if finite {
        number_value(&text)
    } else {
        Value::String(text)
    }
}

fn date_text(days: u32) -> Option<String> {
    let since_epoch = i64::from(days) - (1 << 31);
    let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1)?;
    let date = epoch.checked_add_signed(chrono::TimeDelta::try_days(since_epoch)?)?;
    Some(date.to_string())
}

fn time_text(nanoseconds: i64) -> String {
    let seconds = nanoseconds / 1_000_000_000;
    format!(
        "{:02}:{:02}:{:02}.{:09}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        nanoseconds % 1_000_000_000
    )
}

fn plain_list(items: &[CqlValue]) -> Value {
    items.iter().map(plain).collect()
}

fn plain_optional(value: Option<&CqlValue>) -> Value {
    value.map_or(Value::Null, plain)
}

/// A CQL value as JSON. Types JSON lacks are written as CQL writes them.
fn plain(value: &CqlValue) -> Value {
    match value {
        CqlValue::Ascii(text) | CqlValue::Text(text) => text.as_str().into(),
        CqlValue::Boolean(flag) => (*flag).into(),
        CqlValue::TinyInt(number) => (*number).into(),
        CqlValue::SmallInt(number) => (*number).into(),
        CqlValue::Int(number) => (*number).into(),
        CqlValue::BigInt(number) => (*number).into(),
        CqlValue::Counter(counter) => counter.0.into(),
        CqlValue::Float(number) => float_value(format!("{number:?}"), number.is_finite()),
        CqlValue::Double(number) => float_value(format!("{number:?}"), number.is_finite()),
        CqlValue::Varint(number) => {
            number_value(&integer_digits(number.as_signed_bytes_be_slice()))
        }
        CqlValue::Decimal(number) => {
            let (bytes, scale) = number.as_signed_be_bytes_slice_and_exponent();
            number_value(&decimal_text(&integer_digits(bytes), scale))
        }
        CqlValue::Blob(bytes) => {
            let mut text = String::with_capacity(2 + bytes.len() * 2);
            text.push_str("0x");
            for byte in bytes {
                text.push_str(&format!("{byte:02x}"));
            }
            text.into()
        }
        CqlValue::Date(date) => date_text(date.0).map_or_else(|| date.0.into(), Value::String),
        CqlValue::Time(time) => time_text(time.0).into(),
        CqlValue::Timestamp(at) => chrono::DateTime::from_timestamp_millis(at.0).map_or_else(
            || at.0.into(),
            |time| {
                time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                    .into()
            },
        ),
        CqlValue::Duration(length) => format!(
            "{}mo{}d{}ns",
            length.months, length.days, length.nanoseconds
        )
        .into(),
        CqlValue::Inet(address) => address.to_string().into(),
        CqlValue::Uuid(id) => id.to_string().into(),
        CqlValue::Timeuuid(id) => id.to_string().into(),
        CqlValue::Empty => Value::String(String::new()),
        CqlValue::List(items) | CqlValue::Set(items) | CqlValue::Vector(items) => plain_list(items),
        CqlValue::Tuple(items) => items
            .iter()
            .map(|item| plain_optional(item.as_ref()))
            .collect(),
        CqlValue::UserDefinedType { fields, .. } => Value::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), plain_optional(value.as_ref())))
                .collect(),
        ),
        CqlValue::Map(entries) => plain_map(entries),
        // The driver may learn types this does not know yet.
        other => other.to_string().into(),
    }
}

/// An object when every key is text, else a list of pairs.
fn plain_map(entries: &[(CqlValue, CqlValue)]) -> Value {
    let named: Option<Map<String, Value>> = entries
        .iter()
        .map(|(key, value)| match plain(key) {
            Value::String(name) => Some((name, plain(value))),
            _ => None,
        })
        .collect();
    named.map_or_else(
        || {
            entries
                .iter()
                .map(|(key, value)| json!({"key": plain(key), "value": plain(value)}))
                .collect()
        },
        Value::Object,
    )
}

/// One row as an object. A second column of the same name gets a number.
fn plain_row(names: &[String], row: &[Option<CqlValue>]) -> Value {
    let mut out = Map::new();
    for (name, value) in names.iter().zip(row) {
        let mut free = name.clone();
        let mut number = 2;
        while out.contains_key(&free) {
            free = format!("{name}_{number}");
            number += 1;
        }
        out.insert(free, plain_optional(value.as_ref()));
    }
    Value::Object(out)
}

fn documents(result: QueryResult) -> Result<Vec<Value>, StoreError> {
    if !result.is_rows() {
        return Ok(Vec::new());
    }
    let unreadable =
        |error: String| StoreError::Failed(format!("the rows could not be read: {error}"));
    let rows = result
        .into_rows_result()
        .map_err(|error| unreadable(error.to_string()))?;
    let names: Vec<String> = rows
        .column_specs()
        .iter()
        .map(|column| column.name().to_string())
        .collect();
    let mut out = Vec::with_capacity(rows.rows_num());
    for row in rows
        .rows::<Row>()
        .map_err(|error| unreadable(error.to_string()))?
    {
        let row = row.map_err(|error| unreadable(error.to_string()))?;
        out.push(plain_row(&names, &row.columns));
    }
    Ok(out)
}

fn read_page(page: Option<&str>) -> Result<PagingState, StoreError> {
    match page {
        None => Ok(PagingState::start()),
        Some(text) => STANDARD
            .decode(text)
            .map(PagingState::new_from_raw_bytes)
            .map_err(|_| StoreError::Failed("the page cursor is not valid".into())),
    }
}

fn next_page(state: &PagingStateResponse) -> Option<String> {
    match state {
        PagingStateResponse::HasMorePages { state } => {
            state.as_bytes_slice().map(|bytes| STANDARD.encode(bytes))
        }
        PagingStateResponse::NoMorePages => None,
    }
}

fn query_error(error: ExecutionError) -> StoreError {
    if let ExecutionError::LastAttemptError(RequestAttemptError::DbError(kind, message)) = &error {
        let text = if message.is_empty() {
            kind.to_string()
        } else {
            message.clone()
        };
        return match kind {
            DbError::AuthenticationError => StoreError::SignIn(text),
            DbError::Overloaded => StoreError::Throttled(text),
            // Refused before anything was written.
            DbError::SyntaxError
            | DbError::Invalid
            | DbError::AlreadyExists { .. }
            | DbError::Unauthorized
            | DbError::ConfigError
            | DbError::ProtocolError
            | DbError::Unprepared { .. }
            | DbError::Unavailable { .. }
            | DbError::IsBootstrapping
            | DbError::RateLimitReached { .. } => StoreError::Failed(text),
            // A timeout above all: some replicas may have the change.
            _ => StoreError::Unclear(text),
        };
    }
    let text = error.to_string();
    match error {
        ExecutionError::BadQuery(_)
        | ExecutionError::EmptyPlan
        | ExecutionError::PrepareError(_)
        | ExecutionError::ConnectionPoolError(_)
        | ExecutionError::UseKeyspaceError(_)
        | ExecutionError::LastAttemptError(
            RequestAttemptError::UnableToAllocStreamId
            | RequestAttemptError::SerializationError(_)
            | RequestAttemptError::CqlRequestSerialization(_),
        ) => StoreError::Failed(text),
        ExecutionError::LastAttemptError(RequestAttemptError::BrokenConnectionError(_)) => {
            StoreError::Lost(text)
        }
        _ => StoreError::Unclear(text),
    }
}

fn connect_error(error: NewSessionError, server: &str) -> StoreError {
    let text = error.to_string();
    // The driver nests the server's refusal several errors deep.
    if text.to_ascii_lowercase().contains("authentication") {
        StoreError::SignIn(text)
    } else {
        StoreError::Failed(format!("cannot connect to {server}: {text}"))
    }
}

/// Sends every node's address to the local end of the connection's tunnel,
/// the only way in. One node then answers for the cluster.
struct ThroughTunnel(SocketAddr);

#[async_trait]
impl AddressTranslator for ThroughTunnel {
    async fn translate_address(
        &self,
        _peer: &UntranslatedPeer,
    ) -> Result<SocketAddr, TranslationError> {
        Ok(self.0)
    }
}

/// The local end of the tunnel, when `endpoint` is one and not the server.
fn tunnel_end(
    profile: &ConnectionProfile,
    endpoint: &(String, u16),
) -> Result<Option<SocketAddr>, StoreError> {
    let (host, port) = endpoint;
    // A tunnel to 127.0.0.1 on the far side differs only in its port.
    if profile.server.eq_ignore_ascii_case(host) && profile.port == *port {
        return Ok(None);
    }
    host.parse::<IpAddr>()
        .map(|local| Some(SocketAddr::new(local, *port)))
        .map_err(|_| StoreError::Failed(format!("the tunnel's local address {host} is not usable")))
}

struct Held {
    /// Where the session was opened. A dropped tunnel comes back on another
    /// port, which the session would never find.
    endpoint: (String, u16),
    session: Arc<Session>,
}

struct Cassandra {
    profile: ConnectionProfile,
    user: Option<String>,
    password: Option<Secret>,
    /// By keyspace, since a session has one current keyspace.
    sessions: Mutex<HashMap<Option<String>, Held>>,
}

impl Cassandra {
    async fn session(&self, keyspace: Option<&str>) -> Result<Arc<Session>, StoreError> {
        let slot = keyspace.map(str::to_string);
        // Held while connecting, so that callers waiting for the same
        // keyspace share one session.
        let mut sessions = self.sessions.lock().await;
        let endpoint = TunnelManager::global()
            .endpoint_for(&self.profile)
            .await
            .map_err(|error| StoreError::Failed(error.to_string()))?;
        if let Some(held) = sessions.get(&slot).filter(|held| held.endpoint == endpoint) {
            return Ok(held.session.clone());
        }
        let session = Arc::new(self.connect(keyspace, &endpoint).await?);
        sessions.insert(
            slot,
            Held {
                endpoint,
                session: session.clone(),
            },
        );
        Ok(session)
    }

    async fn connect(
        &self,
        keyspace: Option<&str>,
        endpoint: &(String, u16),
    ) -> Result<Session, StoreError> {
        let (host, port) = endpoint;
        let node = match host.parse::<IpAddr>() {
            Ok(address) => SocketAddr::new(address, *port).to_string(),
            Err(_) => format!("{host}:{port}"),
        };
        let mut builder = SessionBuilder::new()
            .known_node(node)
            .connection_timeout(self.profile.timeout())
            // Another port than the one the user gave, often closed.
            .disallow_shard_aware_port(true)
            .fetch_schema_metadata(false);
        if let Some(local) = tunnel_end(&self.profile, endpoint)? {
            builder = builder.address_translator(Arc::new(ThroughTunnel(local)));
        }
        let mode = self.profile.effective_tls_mode();
        if mode != TlsMode::Disable {
            let tls = sqlly_engines::pg::rustls_config(&self.profile, mode)
                .map_err(|error| StoreError::Failed(error.to_string()))?;
            builder = builder.tls_context(Some(Arc::new(tls)));
        }
        if let Some(user) = &self.user {
            let password = self.password.as_ref().map_or("", Secret::reveal);
            builder = builder.user(user, password);
        }
        if let Some(keyspace) = keyspace {
            builder = builder.use_keyspace(keyspace, true);
        }
        builder
            .build()
            .await
            .map_err(|error| connect_error(error, &self.profile.server))
    }

    async fn names(
        &self,
        statement: &str,
        parent: Option<&str>,
        kind: &str,
    ) -> Result<Vec<Container>, StoreError> {
        let session = self.session(None).await?;
        let result = match parent {
            Some(keyspace) => session.query_unpaged(statement, (keyspace,)).await,
            None => session.query_unpaged(statement, ()).await,
        }
        .map_err(query_error)?;
        Ok(documents(result)?
            .iter()
            .filter_map(|row| row.get("name")?.as_str())
            .map(|name| Container {
                name: name.to_string(),
                parent: parent.map(str::to_string),
                kind: kind.to_string(),
            })
            .collect())
    }

    async fn page(
        &self,
        keyspace: Option<&str>,
        statement: &str,
        page: PagingState,
        limit: usize,
        reads: bool,
    ) -> Result<Page, StoreError> {
        let session = self.session(keyspace).await?;
        let mut query = Statement::new(statement);
        query.set_page_size(limit.clamp(1, MAX_PAGE) as i32);
        // Only a read may be tried again on another node.
        query.set_is_idempotent(reads);
        if !reads {
            // The driver's own policy sends some timeouts again without asking.
            query.set_retry_policy(Some(Arc::new(FallthroughRetryPolicy)));
        }
        query.set_request_timeout(Some(
            self.profile.statement_timeout().unwrap_or(REQUEST_TIMEOUT),
        ));
        let (result, state) = session
            .query_single_page(query, (), page)
            .await
            .map_err(query_error)?;
        Ok(Page {
            documents: documents(result)?,
            next: next_page(&state),
            // Neither server says what a read cost.
            cost: None,
        })
    }
}

#[async_trait]
impl DocStore for Cassandra {
    /// Keyspaces, or the tables and materialized views of one.
    async fn containers(
        &self,
        parent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Container>, StoreError> {
        until_cancelled(cancel, async {
            if parent.is_none() {
                return self
                    .names(
                        "SELECT keyspace_name AS name FROM system_schema.keyspaces",
                        None,
                        "keyspace",
                    )
                    .await;
            }
            let mut found = self
                .names(
                    "SELECT table_name AS name FROM system_schema.tables WHERE keyspace_name = ?",
                    parent,
                    "table",
                )
                .await?;
            found.extend(
                self.names(
                    "SELECT view_name AS name FROM system_schema.views WHERE keyspace_name = ?",
                    parent,
                    "view",
                )
                .await?,
            );
            Ok(found)
        })
        .await
    }

    fn effect(&self, statement: &str) -> Effect {
        effect_of(statement)
    }

    async fn run(
        &self,
        database: Option<&str>,
        statement: &str,
        page: Option<&str>,
        limit: usize,
        allow_writes: bool,
        cancel: &CancellationToken,
    ) -> Result<Page, StoreError> {
        if matches!(LEXER.tokens(statement).as_deref(), Some([Token::Word(word), ..]) if word == "USE")
        {
            return Err(StoreError::NotAllowed(
                "choose the keyspace in SQLly instead of USE, so that other tabs keep theirs"
                    .into(),
            ));
        }
        let effect = effect_of(statement);
        gate(effect, allow_writes)?;
        check_full_scan(statement)?;
        let text = statement.trim().trim_end_matches(';').trim_end();
        let keyspace = database
            .or(self.profile.database.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let page = read_page(page)?;
        until_cancelled(
            cancel,
            self.page(keyspace, text, page, limit, effect == Effect::Read),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{exact_number, test_profile};
    use scylla::value::{CqlDate, CqlDecimal, CqlDuration, CqlTime, CqlTimestamp, CqlVarint};

    #[test]
    fn a_timeout_is_not_a_refusal() {
        use scylla::errors::{BrokenConnectionErrorKind, WriteType};
        use scylla::statement::Consistency;

        let answered = |kind| {
            query_error(ExecutionError::LastAttemptError(
                RequestAttemptError::DbError(kind, String::new()),
            ))
        };
        let (consistency, required) = (Consistency::Quorum, 2);
        let late = answered(DbError::WriteTimeout {
            consistency,
            received: 1,
            required,
            write_type: WriteType::Simple,
        });
        assert!(matches!(late, StoreError::Unclear(_)), "{late:?}");
        let gone = BrokenConnectionErrorKind::TooManyOrphanedStreamIds(5).into();
        let gone =
            ExecutionError::LastAttemptError(RequestAttemptError::BrokenConnectionError(gone));
        let error = query_error(gone);
        assert!(matches!(error, StoreError::Lost(_)), "{error:?}");
        let error = query_error(ExecutionError::RequestTimeout(
            std::time::Duration::from_secs(1),
        ));
        assert!(matches!(error, StoreError::Unclear(_)), "{error:?}");
        for refused in [
            DbError::Invalid,
            DbError::Unavailable {
                consistency,
                required,
                alive: 1,
            },
        ] {
            let error = answered(refused);
            assert!(matches!(error, StoreError::Failed(_)), "{error:?}");
        }
    }

    #[test]
    fn anything_not_proven_to_read_is_a_write() {
        for read in [
            "SELECT * FROM ks.t WHERE a = 'x; DELETE'",
            "// note\nselect json * from t;",
            "SELECT $$it's$$ FROM t",
            "DESCRIBE TABLES",
            "LIST ROLES;",
        ] {
            assert_eq!(effect_of(read), Effect::Read, "{read}");
        }
        for write in [
            "",
            "INSERT INTO t (a) VALUES (1)",
            "BEGIN BATCH DELETE FROM t WHERE a=1; APPLY BATCH",
            "TRUNCATE t",
            "USE ks",
            "// SELECT\nDROP TABLE t",
            "SELECT 1; DROP TABLE t",
            "LIST ROLES; DROP TABLE t",
            "SELECT 'open",
            // Cassandra ends a line comment at a lone carriage return too.
            "-- \rDROP TABLE t /*\nSELECT 1 */",
            "GRANT SELECT ON t TO x",
        ] {
            assert_eq!(effect_of(write), Effect::Write, "{write}");
        }
    }

    #[test]
    fn a_total_over_a_table_must_be_asked_for() {
        assert!(check_full_scan("SELECT COUNT (*) AS user_count FROM users;").is_err());
        assert!(check_full_scan("SELECT count(*) FROM users ALLOW FILTERING").is_ok());
        assert!(check_full_scan("SELECT max(a) FROM users WHERE id = 1").is_ok());
        assert!(check_full_scan("SELECT * FROM users").is_ok());
        assert!(check_full_scan("SELECT \"count\" FROM users").is_ok());
    }

    #[test]
    fn whole_numbers_of_any_size_keep_their_digits() {
        for (bytes, digits) in [
            (vec![], "0"),
            (vec![0], "0"),
            (vec![0x7f], "127"),
            (vec![0x80], "-128"),
            (vec![0xff], "-1"),
            (vec![0x00, 0xff], "255"),
            (vec![0x01, 0, 0, 0, 0, 0, 0, 0, 0], "18446744073709551616"),
            (vec![0xff, 0, 0, 0, 0, 0, 0, 0, 0], "-18446744073709551616"),
            (vec![0x3b, 0x9a, 0xca, 0x00], "1000000000"),
        ] {
            assert_eq!(integer_digits(&bytes), digits);
        }
        let big = CqlVarint::from_signed_bytes_be(vec![0x01, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            exact_number(&plain(&CqlValue::Varint(big))),
            Some("18446744073709551616")
        );
    }

    #[test]
    fn decimals_are_placed_without_rounding() {
        assert_eq!(decimal_text("12345", 2), "123.45");
        assert_eq!(decimal_text("-5", 3), "-0.005");
        assert_eq!(decimal_text("7", 0), "7");
        assert_eq!(decimal_text("7", -3), "7e3");
        assert_eq!(decimal_text("7", i32::MAX), "7e-2147483647");
        assert_eq!(decimal_text("7", i32::MIN), "7e2147483648");
        let price = CqlDecimal::from_signed_be_bytes_and_exponent(vec![0x30, 0x39], 2);
        assert_eq!(plain(&CqlValue::Decimal(price)), json!(123.45));
    }

    #[test]
    fn values_are_written_as_cql_writes_them() {
        for (value, shown) in [
            (CqlValue::Date(CqlDate(1 << 31)), json!("1970-01-01")),
            (
                CqlValue::Timestamp(CqlTimestamp(0)),
                json!("1970-01-01T00:00:00.000Z"),
            ),
            (
                CqlValue::Time(CqlTime(3_661_000_000_001)),
                json!("01:01:01.000000001"),
            ),
            (CqlValue::Blob(vec![0, 255]), json!("0x00ff")),
            (CqlValue::Float(0.1), json!(0.1)),
            (CqlValue::Double(f64::NAN), json!("NaN")),
            (
                CqlValue::Duration(CqlDuration {
                    months: 1,
                    days: 2,
                    nanoseconds: 3,
                }),
                json!("1mo2d3ns"),
            ),
            (
                CqlValue::Map(vec![(CqlValue::Text("a".into()), CqlValue::Int(1))]),
                json!({"a": 1}),
            ),
            (
                CqlValue::Map(vec![(CqlValue::Int(1), CqlValue::Int(2))]),
                json!([{"key": 1, "value": 2}]),
            ),
            (
                CqlValue::Tuple(vec![None, Some(CqlValue::Boolean(true))]),
                json!([null, true]),
            ),
        ] {
            assert_eq!(plain(&value), shown);
        }
    }

    #[test]
    fn columns_of_one_name_are_all_kept() {
        let names = ["a".to_string(), "a".to_string()];
        let row = [Some(CqlValue::Int(1)), None];
        assert_eq!(plain_row(&names, &row), json!({"a": 1, "a_2": null}));
    }

    #[test]
    fn page_cursors_survive_a_round_trip() {
        let state = PagingState::new_from_raw_bytes(vec![1, 2, 255]);
        let text = next_page(&PagingStateResponse::HasMorePages {
            state: state.clone(),
        })
        .unwrap();
        assert_eq!(read_page(Some(&text)).unwrap(), state);
        assert_eq!(next_page(&PagingStateResponse::NoMorePages), None);
        assert!(read_page(Some("%")).is_err());
    }

    #[test]
    fn a_tunnel_is_seen_even_to_the_far_machines_own_address() {
        let mut profile = test_profile("127.0.0.1", "");
        profile.port = 9042;
        let end = |port| ("127.0.0.1".to_string(), port);
        assert_eq!(tunnel_end(&profile, &end(9042)), Ok(None));
        let local = "127.0.0.1:50123".parse().unwrap();
        assert_eq!(tunnel_end(&profile, &end(50123)), Ok(Some(local)));
        profile.server = "cassandra.corp".into();
        assert_eq!(tunnel_end(&profile, &end(50123)), Ok(Some(local)));
        let itself = ("cassandra.corp".to_string(), 9042);
        assert_eq!(tunnel_end(&profile, &itself), Ok(None));
    }

    #[test]
    fn names_are_quoted() {
        assert_eq!(
            browse_statement(Some("ks"), "a\"b"),
            "SELECT * FROM \"ks\".\"a\"\"b\""
        );
        assert!(open(&test_profile("", ""), None).is_err());
        assert!(open(&test_profile("http://cassandra", ""), None).is_err());
        assert!(open(&test_profile("cassandra", "u"), Some("p")).is_ok());
    }
}
