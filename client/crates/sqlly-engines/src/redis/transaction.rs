//! `MULTI … EXEC` in an editor script, read as one transaction.
//!
//! Inside `MULTI` every command answers `QUEUED` and `EXEC` answers one
//! array with a reply per queued command. The script runner follows the
//! block so `EXEC`'s result reads as the transaction: one row per queued
//! command (its line, the command and its reply) instead of a nested array.
//! It also says plainly what happened when the transaction did not run as
//! written: `DISCARD`, an `EXEC` aborted by `WATCH` (nil reply), an
//! `EXECABORT` after a command failed to queue, a queued command that failed
//! inside an `EXEC` (Redis does not roll the others back), and a `MULTI`
//! left open at the end of the script, which is discarded so the connection
//! does not keep queuing the next run's commands.
//!
//! Cluster connections refuse `MULTI`/`EXEC`/`DISCARD` before they are sent
//! (see `cluster::refusal`), and a Sentinel script that writes always runs on
//! the master, so this only ever follows one connection.

use redis::Value;
use sqlly_core::{CellValue, StudioResult};
use sqlly_intel::query::safety::redis::RedisCommand;

use super::RedisClient;
use super::shape::{self, Shaped};

/// The longest command text shown in an `EXEC` row.
const MAX_COMMAND_CHARS: usize = 200;

/// An open `MULTI`: its line and the commands queued since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Open {
    multi_line: usize,
    queued: Vec<RedisCommand>,
    /// Lines that failed to queue (only reachable with "Keep running").
    queue_failed: Vec<usize>,
}

/// Tracks the `MULTI` block a script is inside, if any.
#[derive(Debug, Default)]
pub(super) struct Transaction {
    open: Option<Open>,
}

impl Transaction {
    /// True for the `EXEC` closing an open `MULTI`: it is sent through
    /// [`Transaction::run_exec`] so a failed queued command keeps its own row.
    pub(super) fn handles(&self, command: &RedisCommand) -> bool {
        self.open.is_some() && command.name() == "EXEC"
    }

    /// Fold in a command that succeeded. Returns the result set to show
    /// (an `EXEC` reply becomes one row per queued command) and a note for
    /// Messages when the transaction did not run as written.
    pub(super) fn ran(
        &mut self,
        command: &RedisCommand,
        shaped: Shaped,
    ) -> (Shaped, Option<String>) {
        match command.name().as_str() {
            "MULTI" => {
                if self.open.is_none() {
                    self.open = Some(Open {
                        multi_line: command.line,
                        ..Open::default()
                    });
                }
                (shaped, None)
            }
            "EXEC" => match self.open.take() {
                Some(open) => exec_result(command.line, &open, shaped),
                None => (shaped, None),
            },
            "DISCARD" => match self.open.take() {
                Some(open) => {
                    let note = format!(
                        "line {}: DISCARD dropped the transaction started on line {}; none of its {} did run",
                        command.line,
                        open.multi_line,
                        commands_phrase(open.queued.len() + open.queue_failed.len()),
                    );
                    (shaped, Some(note))
                }
                None => (shaped, None),
            },
            _ => {
                if let Some(open) = self.open.as_mut() {
                    open.queued.push(command.clone());
                }
                (shaped, None)
            }
        }
    }

    /// Fold in a command the server rejected (the script keeps running).
    /// Returns a note for Messages when the rejection ends the transaction.
    pub(super) fn failed(&mut self, command: &RedisCommand, error_text: &str) -> Option<String> {
        self.open.as_ref()?;
        let name = command.name();
        match name.as_str() {
            // A nested MULTI is refused; the open block carries on.
            "MULTI" => None,
            "EXEC" => {
                let open = self.open.take()?;
                let total = open.queued.len() + open.queue_failed.len();
                if error_text.contains("EXECABORT") {
                    let lines = open
                        .queue_failed
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let because = if open.queue_failed.is_empty() {
                        "a command failed while it was being queued".to_string()
                    } else if open.queue_failed.len() == 1 {
                        format!("line {lines} failed while it was being queued")
                    } else {
                        format!("lines {lines} failed while they were being queued")
                    };
                    Some(format!(
                        "line {}: the transaction started on line {} was aborted because {because}; none of its {} ran",
                        command.line,
                        open.multi_line,
                        commands_phrase(total),
                    ))
                } else {
                    None
                }
            }
            "DISCARD" => {
                self.open = None;
                None
            }
            _ => {
                if let Some(open) = self.open.as_mut() {
                    open.queue_failed.push(command.line);
                }
                None
            }
        }
    }

    /// The script is ending early (an error or cancel) with a `MULTI` still
    /// open: discard it so the connection does not queue later commands.
    pub(super) async fn discard_if_open(&mut self, client: &RedisClient) {
        if self.open.take().is_some() {
            client.run_cleanup("DISCARD").await;
        }
    }

    /// The script ran to its end. A `MULTI` with no `EXEC`/`DISCARD` is
    /// discarded, and the returned warning says so.
    pub(super) async fn finish(&mut self, client: &RedisClient) -> Option<String> {
        let open = self.open.take()?;
        client.run_cleanup("DISCARD").await;
        Some(unbalanced_warning(&open))
    }
}

fn unbalanced_warning(open: &Open) -> String {
    format!(
        "Warning: line {}: MULTI has no EXEC or DISCARD before the end of the script, so its {} never ran. SQLly discarded the transaction so the connection does not keep queuing commands.",
        open.multi_line,
        commands_phrase(open.queued.len() + open.queue_failed.len()),
    )
}

fn commands_phrase(count: usize) -> String {
    if count == 1 {
        "1 queued command".to_string()
    } else {
        format!("{count} queued commands")
    }
}

impl Transaction {
    /// Send the `EXEC` closing the open block, keeping a failed queued
    /// command's error in its own entry of the reply. Each entry is folded
    /// to the form its own command's reply takes elsewhere in the grid.
    pub(super) async fn run_exec(
        &self,
        client: &RedisClient,
        command: &RedisCommand,
    ) -> StudioResult<Shaped> {
        client.analysis_cache.clear();
        let value = client
            .run_args_keeping_nested_errors(&command.args)
            .await
            .map_err(|e| super::prefix_line(command.line, e))?;
        let queued = self
            .open
            .as_ref()
            .map(|o| o.queued.as_slice())
            .unwrap_or(&[]);
        Ok(shape::generic(exec_entries(queued, value)))
    }
}

/// `EXEC`'s array with each entry folded the way its own command's reply
/// is, and errors turned into readable `(error) …` text.
fn exec_entries(queued: &[RedisCommand], value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .enumerate()
                .map(|(i, item)| match item {
                    Value::ServerError(error) => {
                        Value::SimpleString(format!("{ERROR_MARK}{error}"))
                    }
                    other => match queued.get(i) {
                        Some(command) => super::hello::resp2_form(&command.args, other),
                        None => other,
                    },
                })
                .collect(),
        ),
        other => other,
    }
}

/// Turn `EXEC`'s array (shaped generically) into one row per queued
/// command, or explain a nil reply.
fn exec_result(line: usize, open: &Open, shaped: Shaped) -> (Shaped, Option<String>) {
    let columns: Vec<&str> = shaped.columns.iter().map(|c| c.name.as_str()).collect();
    let count = commands_phrase(open.queued.len());
    if columns == ["result"] && shaped.rows.first().map(|r| &r[0]) == Some(&CellValue::Null) {
        let text =
            format!("aborted: a WATCHed key changed before EXEC, so none of the {count} ran");
        let note = format!(
            "line {line}: the transaction started on line {} was aborted: a WATCHed key changed before EXEC, so none of its {count} ran",
            open.multi_line
        );
        return (
            Shaped::new(&[("result", "string")], vec![vec![CellValue::String(text)]]),
            Some(note),
        );
    }
    if columns != ["index", "value"] {
        return (shaped, None);
    }
    let mut failures = Vec::new();
    let rows = shaped
        .rows
        .into_iter()
        .enumerate()
        .map(|(i, mut row)| {
            let reply = if row.len() > 1 {
                row.swap_remove(1)
            } else {
                CellValue::Null
            };
            let queued = open.queued.get(i);
            if let (Some(queued), CellValue::String(text)) = (queued, &reply)
                && let Some(error) = text.strip_prefix(ERROR_MARK)
            {
                failures.push(format!("line {}: {error}", queued.line));
            }
            vec![
                queued
                    .map(|q| CellValue::I64(q.line as i64))
                    .unwrap_or(CellValue::Null),
                queued
                    .map(|q| CellValue::String(short_command(q)))
                    .unwrap_or(CellValue::Null),
                reply,
            ]
        })
        .collect();
    let note = (!failures.is_empty()).then(|| {
        format!(
            "line {line}: EXEC ran the transaction, but {} failed inside it ({}). Redis does not roll back, so the other commands took effect.",
            if failures.len() == 1 {
                "1 command".to_string()
            } else {
                format!("{} commands", failures.len())
            },
            failures.join("; ")
        )
    });
    (
        Shaped::new(
            &[
                ("line", "integer"),
                ("command", "string"),
                ("reply", "string"),
            ],
            rows,
        ),
        note,
    )
}

/// How a failed queued command's entry reads in the `reply` column.
const ERROR_MARK: &str = "(error) ";

fn short_command(command: &RedisCommand) -> String {
    let text = command.to_cli_line();
    if text.chars().count() <= MAX_COMMAND_CHARS {
        return text;
    }
    let cut = text
        .char_indices()
        .nth(MAX_COMMAND_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    format!("{}…", &text[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::query::safety::redis::parse_script;

    fn script(text: &str) -> Vec<RedisCommand> {
        parse_script(text).expect("parses")
    }

    fn queued() -> Shaped {
        shape::generic(Value::SimpleString("QUEUED".into()))
    }

    fn ok() -> Shaped {
        shape::generic(Value::Okay)
    }

    /// Run the queueing part of `text` (every line before its last) through
    /// the tracker, as the script runner does.
    fn tracker_after(commands: &[RedisCommand]) -> Transaction {
        let mut transaction = Transaction::default();
        for command in commands {
            let reply = if command.name() == "MULTI" {
                ok()
            } else {
                queued()
            };
            transaction.ran(command, reply);
        }
        transaction
    }

    #[test]
    fn exec_reads_as_one_row_per_queued_command() {
        let commands = script("MULTI\nSET a 1\nINCR n\n\nGET a\nEXEC");
        let (body, exec) = commands.split_at(4);
        let mut transaction = tracker_after(body);
        assert!(transaction.handles(&exec[0]));
        let reply = shape::generic(exec_entries(
            &body[1..],
            Value::Array(vec![
                Value::Okay,
                Value::Int(4),
                Value::BulkString(b"1".to_vec()),
            ]),
        ));
        let (shaped, note) = transaction.ran(&exec[0], reply);
        assert_eq!(note, None);
        let names: Vec<&str> = shaped.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["line", "command", "reply"]);
        assert_eq!(
            shaped.rows,
            vec![
                vec![
                    CellValue::I64(2),
                    CellValue::String("SET a 1".into()),
                    CellValue::String("OK".into())
                ],
                vec![
                    CellValue::I64(3),
                    CellValue::String("INCR n".into()),
                    CellValue::I64(4)
                ],
                vec![
                    CellValue::I64(5),
                    CellValue::String("GET a".into()),
                    CellValue::String("1".into())
                ],
            ]
        );
        assert!(!transaction.handles(&exec[0]), "the block is closed");
    }

    #[test]
    fn a_queued_command_failing_inside_exec_keeps_its_row_and_is_reported() {
        let commands = script("MULTI\nSET a x\nINCR a\nEXEC");
        let (body, exec) = commands.split_at(3);
        let mut transaction = tracker_after(body);
        let error = redis::parse_redis_value(b"-ERR value is not an integer or out of range\r\n")
            .expect("parses");
        let reply = shape::generic(exec_entries(
            &body[1..],
            Value::Array(vec![Value::Okay, error]),
        ));
        let (shaped, note) = transaction.ran(&exec[0], reply);
        match &shaped.rows[1][2] {
            CellValue::String(text) => assert!(
                text.starts_with("(error) ") && text.contains("not an integer"),
                "{text}"
            ),
            other => panic!("{other:?}"),
        }
        let note = note.expect("the failure is reported");
        assert!(
            note.starts_with("line 4: EXEC ran the transaction"),
            "{note}"
        );
        assert!(note.contains("line 3:"), "{note}");
        assert!(note.contains("does not roll back"), "{note}");
    }

    #[test]
    fn exec_aborted_by_watch_says_so() {
        let commands = script("WATCH a\nMULTI\nSET a 1\nEXEC");
        let (body, exec) = commands.split_at(3);
        let mut transaction = tracker_after(body);
        let (shaped, note) = transaction.ran(&exec[0], shape::generic(Value::Nil));
        assert_eq!(shaped.columns[0].name, "result");
        match &shaped.rows[0][0] {
            CellValue::String(text) => {
                assert!(text.contains("WATCHed key changed"), "{text}");
                assert!(text.contains("1 queued command"), "{text}");
            }
            other => panic!("{other:?}"),
        }
        let note = note.expect("explained");
        assert!(
            note.contains("line 4:") && note.contains("line 2"),
            "{note}"
        );
    }

    #[test]
    fn discard_reports_what_was_dropped() {
        let commands = script("MULTI\nSET a 1\nSET b 2\nDISCARD\nGET a");
        let (body, rest) = commands.split_at(3);
        let mut transaction = tracker_after(body);
        let (_, note) = transaction.ran(&rest[0], ok());
        let note = note.expect("explained");
        assert!(note.starts_with("line 4: DISCARD"), "{note}");
        assert!(note.contains("2 queued commands"), "{note}");
        // After the block a command is not queued.
        let (_, note) = transaction.ran(&rest[1], ok());
        assert_eq!(note, None);
        assert!(transaction.open.is_none());
    }

    #[test]
    fn execabort_names_the_line_that_failed_to_queue() {
        let commands = script("MULTI\nSET a 1\nBADCMD\nEXEC");
        let mut transaction = tracker_after(&commands[..2]);
        assert_eq!(
            transaction.failed(&commands[2], "line 3: ERR unknown command 'BADCMD'"),
            None
        );
        let note = transaction
            .failed(
                &commands[3],
                "line 4: EXECABORT Transaction discarded because of previous errors.",
            )
            .expect("explained");
        assert!(
            note.contains("line 3 failed while it was being queued"),
            "{note}"
        );
        assert!(note.contains("none of its 2 queued commands ran"), "{note}");
        assert!(transaction.open.is_none());
    }

    #[test]
    fn an_unclosed_multi_is_a_warning() {
        let commands = script("MULTI\nSET a 1");
        let transaction = tracker_after(&commands);
        let open = transaction.open.clone().expect("still open");
        let warning = unbalanced_warning(&open);
        assert!(warning.starts_with("Warning: line 1: MULTI has no EXEC or DISCARD"));
        assert!(warning.contains("1 queued command never ran"), "{warning}");
    }

    #[test]
    fn exec_outside_a_block_is_left_alone() {
        let commands = script("EXEC");
        let mut transaction = Transaction::default();
        assert!(!transaction.handles(&commands[0]));
        let shaped = shape::generic(Value::Nil);
        let (same, note) = transaction.ran(&commands[0], shaped.clone());
        assert_eq!(same, shaped);
        assert_eq!(note, None);
    }
}
