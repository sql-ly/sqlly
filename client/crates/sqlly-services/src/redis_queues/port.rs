//! Command batches over the shared query executor, so a queue read takes the
//! same route as a query tab: pool, relay, cluster routing and the
//! connection's own policy. One result set comes back per command.

use std::sync::Arc;

use async_trait::async_trait;
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_intel::query::safety::redis::{apply_redis_policy, quote_argument};
use tokio_util::sync::CancellationToken;

use crate::tool_read::{ReadError, ToolTable};
use crate::{QueryEvent, QueryExecutor};

/// Rows kept from one command.
const ROW_CAP: usize = 20_000;
const ROW_BUFFER: usize = 256;

/// One command: its name and arguments, byte for byte.
pub type Cmd = Vec<Vec<u8>>;

pub fn cmd<const N: usize>(parts: [&[u8]; N]) -> Cmd {
    parts.iter().map(|part| part.to_vec()).collect()
}

/// The commands as a script a query tab runs, one per line.
pub fn script(commands: &[Cmd]) -> String {
    commands
        .iter()
        .map(|command| {
            command
                .iter()
                .map(|arg| quote_argument(arg))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
pub trait Port: Send + Sync {
    /// Run commands that only read. Refused, not sent, if one does not.
    async fn read(&self, commands: &[Cmd]) -> Result<Vec<ToolTable>, ReadError>;
    /// Run commands that change data, after the user confirmed them.
    async fn change(&self, commands: &[Cmd]) -> Result<Vec<ToolTable>, ReadError>;
}

pub struct RedisPort {
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    cancel: CancellationToken,
}

impl RedisPort {
    pub fn new(
        executor: Arc<dyn QueryExecutor>,
        profile: ConnectionProfile,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            executor,
            profile,
            cancel,
        }
    }

    async fn run(&self, commands: &[Cmd]) -> Result<Vec<ToolTable>, ReadError> {
        let text = script(commands);
        let mut handle = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(ReadError::Cancelled),
            handle = self.executor.execute_full_values(&self.profile, None, &text, ROW_BUFFER) => {
                handle.map_err(|e| ReadError::Failed(e.to_string()))?
            }
        };
        let mut sets: Vec<ToolTable> = Vec::with_capacity(commands.len());
        loop {
            let event = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    let _ = self.executor.cancel(&handle.task_id).await;
                    return Err(ReadError::Cancelled);
                }
                event = handle.events.recv() => event,
            };
            match event {
                Some(QueryEvent::ResultSet { index, columns }) => {
                    if index != sets.len() {
                        return Err(ReadError::EndedEarly);
                    }
                    sets.push(ToolTable {
                        columns,
                        ..Default::default()
                    });
                }
                Some(QueryEvent::Rows { index, rows }) => {
                    if let Some(set) = sets.get_mut(index) {
                        let room = ROW_CAP.saturating_sub(set.rows.len());
                        set.truncated |= rows.len() > room;
                        set.rows.extend(rows.into_iter().take(room));
                    }
                }
                Some(
                    QueryEvent::SpillWindow { index, .. } | QueryEvent::RowsProgress { index, .. },
                ) => {
                    if let Some(set) = sets.get_mut(index) {
                        set.truncated = true;
                    }
                }
                Some(QueryEvent::Error { message }) => return Err(ReadError::Failed(message)),
                Some(QueryEvent::Cancelled) => return Err(ReadError::Cancelled),
                Some(QueryEvent::Completed { .. }) => break,
                Some(_) => {}
                None => return Err(ReadError::EndedEarly),
            }
        }
        // Replies are matched to commands by position.
        if sets.len() == commands.len() {
            Ok(sets)
        } else {
            Err(ReadError::EndedEarly)
        }
    }
}

#[async_trait]
impl Port for RedisPort {
    async fn read(&self, commands: &[Cmd]) -> Result<Vec<ToolTable>, ReadError> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        let text = script(commands);
        let verdict =
            sqlly_intel::query::safety::classify_select_only_for(self.profile.database_type, &text);
        if !verdict.select_only {
            return Err(ReadError::NotARead(verdict.reason.unwrap_or_default()));
        }
        self.run(commands).await
    }

    async fn change(&self, commands: &[Cmd]) -> Result<Vec<ToolTable>, ReadError> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        // The driver applies the policy too; this refuses before connecting.
        apply_redis_policy(&self.profile, &script(commands))
            .map_err(|e| ReadError::Failed(e.to_string()))?;
        self.run(commands).await
    }
}

/// The exact bytes of a string cell. Numbers become their text.
pub fn bytes(cell: &CellValue) -> Option<Vec<u8>> {
    match cell {
        CellValue::String(s) => Some(s.as_bytes().to_vec()),
        CellValue::Bytes(b) => Some(b.clone()),
        CellValue::I64(n) => Some(n.to_string().into_bytes()),
        CellValue::F64(f) => Some(f.to_string().into_bytes()),
        CellValue::Null | CellValue::Bool(_) => None,
    }
}

pub fn text(cell: &CellValue) -> Option<String> {
    bytes(cell).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// A finite number, also when the server sent it as text.
pub fn number(cell: &CellValue) -> Option<f64> {
    match cell {
        CellValue::I64(n) => Some(*n as f64),
        CellValue::F64(f) => Some(*f),
        CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n: &f64| n.is_finite())
}

pub fn integer(cell: &CellValue) -> Option<i64> {
    match cell {
        CellValue::I64(n) => Some(*n),
        CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// The reply of a command that answers one value.
pub fn scalar(table: &ToolTable) -> Option<&CellValue> {
    table.rows.first()?.first()
}

pub fn count(table: Option<&ToolTable>) -> Option<i64> {
    integer(scalar(table?)?)
}

pub fn scalar_text(table: Option<&ToolTable>) -> Option<String> {
    text(scalar(table?)?)
}

/// The elements of a list reply, nil ones included, in order.
pub fn items(table: &ToolTable) -> Vec<CellValue> {
    let at = table.column(&["value"]).unwrap_or(0);
    table
        .rows
        .iter()
        .map(|row| row.get(at).cloned().unwrap_or(CellValue::Null))
        .collect()
}

/// Name and value pairs, whether they came as two columns or as a flat list.
pub fn pairs(table: &ToolTable) -> Vec<(Vec<u8>, CellValue)> {
    if table.column(&["index"]) == Some(0) {
        return items(table)
            .chunks(2)
            .filter_map(|pair| {
                Some((
                    bytes(&pair[0])?,
                    pair.get(1).cloned().unwrap_or(CellValue::Null),
                ))
            })
            .collect();
    }
    table
        .rows
        .iter()
        .filter_map(|row| {
            Some((
                bytes(row.first()?)?,
                row.get(1).cloned().unwrap_or(CellValue::Null),
            ))
        })
        .collect()
}

/// The server's clock in milliseconds, from a `TIME` reply.
pub fn server_ms(table: Option<&ToolTable>) -> Option<i64> {
    let parts = items(table?);
    let seconds = integer(parts.first()?)?;
    let micros = parts.get(1).and_then(integer).unwrap_or(0);
    seconds.checked_mul(1000)?.checked_add(micros / 1000)
}

#[cfg(test)]
pub mod fake {
    //! A port that answers from a table of command lines.

    use std::collections::HashMap;
    use std::sync::Mutex;

    use sqlly_core::ResultColumn;

    use super::*;

    #[derive(Default)]
    pub struct FakePort {
        replies: HashMap<String, ToolTable>,
        pub sent: Mutex<Vec<String>>,
    }

    pub fn table(columns: &[&str], rows: Vec<Vec<CellValue>>) -> ToolTable {
        ToolTable {
            columns: columns
                .iter()
                .map(|name| ResultColumn {
                    name: name.to_string(),
                    data_type: "string".into(),
                    nullable: true,
                })
                .collect(),
            rows,
            truncated: false,
        }
    }

    pub fn one(value: CellValue) -> ToolTable {
        table(&["value"], vec![vec![value]])
    }

    pub fn list(values: Vec<CellValue>) -> ToolTable {
        table(
            &["index", "value"],
            values
                .into_iter()
                .enumerate()
                .map(|(i, value)| vec![CellValue::I64(i as i64), value])
                .collect(),
        )
    }

    pub fn two(columns: [&str; 2], rows: Vec<(CellValue, CellValue)>) -> ToolTable {
        table(
            &columns,
            rows.into_iter().map(|(a, b)| vec![a, b]).collect(),
        )
    }

    pub fn s(text: &str) -> CellValue {
        CellValue::String(text.into())
    }

    /// A `SQLLY.KEYS` page.
    pub fn keys(rows: &[(&str, &str)], cursor: &str) -> ToolTable {
        table(
            &["key", "type", "ttl_seconds", "complete", "cursor"],
            rows.iter()
                .map(|(key, kind)| {
                    vec![
                        s(key),
                        s(kind),
                        CellValue::Null,
                        CellValue::Bool(cursor == "0"),
                        s(cursor),
                    ]
                })
                .collect(),
        )
    }

    impl FakePort {
        pub fn on(mut self, line: &str, reply: ToolTable) -> Self {
            self.replies.insert(line.to_string(), reply);
            self
        }

        fn answer(&self, commands: &[Cmd]) -> Result<Vec<ToolTable>, ReadError> {
            Ok(commands
                .iter()
                .map(|command| {
                    let line = script(std::slice::from_ref(command));
                    self.sent.lock().unwrap().push(line.clone());
                    self.replies.get(&line).cloned().unwrap_or_else(|| {
                        // What Redis answers about a key that is not there.
                        match line.split(' ').next().unwrap_or_default() {
                            "TYPE" => one(s("none")),
                            "GET" | "HGET" | "LINDEX" => one(CellValue::Null),
                            "HMGET" => list(vec![CellValue::Null; command.len() - 2]),
                            "LRANGE" | "SMEMBERS" | "XREVRANGE" | "FT._LIST" => list(Vec::new()),
                            "HGETALL" => two(["field", "value"], Vec::new()),
                            "ZRANGE" | "ZREVRANGE" => two(["member", "score"], Vec::new()),
                            "SQLLY.KEYS" => keys(&[], "0"),
                            _ => one(CellValue::I64(0)),
                        }
                    })
                })
                .collect())
        }
    }

    #[async_trait]
    impl Port for FakePort {
        async fn read(&self, commands: &[Cmd]) -> Result<Vec<ToolTable>, ReadError> {
            assert_eq!(
                sqlly_intel::query::safety::redis::first_write_command(&script(commands)),
                None,
                "a read must not write"
            );
            self.answer(commands)
        }

        async fn change(&self, commands: &[Cmd]) -> Result<Vec<ToolTable>, ReadError> {
            self.answer(commands)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_keeps_hostile_names_byte_for_byte() {
        let hostile = b"q \"x\"\n\\ \x00\xff'\r";
        let text = script(&[cmd([b"LLEN", hostile]), cmd([b"TYPE", b"#a"])]);
        assert_eq!(text.lines().count(), 2);
        let parsed = sqlly_intel::query::safety::redis::parse_script(&text).unwrap();
        assert_eq!(parsed[0].args[1], hostile.to_vec());
        assert_eq!(parsed[1].args[1], b"#a".to_vec());
    }

    #[test]
    fn pairs_read_both_reply_forms() {
        let flat = fake::list(vec![fake::s("a"), CellValue::I64(1), fake::s("b")]);
        assert_eq!(
            pairs(&flat),
            vec![
                (b"a".to_vec(), CellValue::I64(1)),
                (b"b".to_vec(), CellValue::Null)
            ]
        );
        let map = fake::two(["field", "value"], vec![(fake::s("a"), CellValue::I64(1))]);
        assert_eq!(pairs(&map), vec![(b"a".to_vec(), CellValue::I64(1))]);
    }

    #[test]
    fn the_server_clock_is_read_from_both_parts() {
        let reply = fake::list(vec![fake::s("1700000000"), fake::s("250000")]);
        assert_eq!(server_ms(Some(&reply)), Some(1_700_000_000_250));
        assert_eq!(server_ms(None), None);
    }
}
