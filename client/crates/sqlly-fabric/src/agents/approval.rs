//! Approval of remote tool calls.
//!
//! Every call needs the user's answer to a plan naming the server, the tool
//! and the arguments. A tool counts as able to change data until the user
//! says it only reads; what the server claims about it is shown, not used.
//!
//! Text that can change a warehouse or a KQL database is never sent this way.
//! It belongs in a query tab, where the rules of the saved connection apply.

use std::collections::HashSet;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::mcp_wire::{ArgumentProblem, McpTool};
use super::servers::{McpServer, ServerKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// The user said this tool only reads.
    Read,
    Write,
}

/// Tools the user marked as only reading, for this session. An entry covers
/// one exact description of one tool on one server: a server that changes
/// the tool loses it.
#[derive(Clone, Debug, Default)]
pub struct ReadOnlyTools {
    marked: HashSet<String>,
}

impl ReadOnlyTools {
    pub fn access(&self, server: &McpServer, tool: &McpTool) -> Access {
        if self.marked.contains(&fingerprint(server, tool)) {
            Access::Read
        } else {
            Access::Write
        }
    }

    pub fn set(&mut self, server: &McpServer, tool: &McpTool, reads_only: bool) {
        let key = fingerprint(server, tool);
        if reads_only {
            self.marked.insert(key);
        } else {
            self.marked.remove(&key);
        }
    }
}

fn fingerprint(server: &McpServer, tool: &McpTool) -> String {
    let mut hash = Sha256::new();
    for part in [server.url.as_str(), &tool.name, tool.definition()] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// What the app's safety check says about the SQL or KQL in a call. It can
/// only raise the bar: a tool stays a write when its text only reads, because
/// the server decides what the tool really does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlEffect {
    SelectOnly,
    Changes { reason: String },
}

/// A call waiting for the user's answer.
#[derive(Clone, Debug, PartialEq)]
pub struct CallPlan {
    server: McpServer,
    tool: McpTool,
    arguments: Map<String, Value>,
    access: Access,
    sql: Option<SqlEffect>,
    holds_command: bool,
}

/// The user's answer to a [`CallPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallAnswer {
    Accepted,
    /// The tool's name, typed.
    TypedTool(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotApproved {
    /// The tool's name was not typed, or not correctly.
    ToolNameRequired,
    /// See [`CallPlan::needs_query_tab`].
    NeedsQueryTab,
}

impl CallPlan {
    pub fn new(
        server: McpServer,
        tool: McpTool,
        arguments: Map<String, Value>,
        access: Access,
    ) -> Result<Self, ArgumentProblem> {
        tool.check_arguments(&arguments)?;
        // The user marked the tool as reading, which says nothing about
        // text that can hold a command and that no check looks at.
        let unchecked =
            server.kind == ServerKind::Warehouse && holds_unchecked_text(&tool, &arguments);
        // Beside the statement, a tool that only reads may get names. Any
        // other tool could run what a name stands for.
        let holds_command =
            unchecked && (access == Access::Write || holds_unchecked_statement(&tool, &arguments));
        let access = if unchecked { Access::Write } else { access };
        Ok(Self {
            server,
            tool,
            arguments,
            access,
            sql: None,
            holds_command,
        })
    }

    /// Runs the safety check over every statement of the call. Text that can
    /// change data makes the call a write, also on a tool marked read-only.
    pub fn checked(mut self, check: impl Fn(ServerKind, &str) -> SqlEffect) -> Self {
        let mut effect = None;
        for text in self.statements() {
            let found = check(self.server.kind, text);
            let changes = matches!(found, SqlEffect::Changes { .. });
            effect = Some(found);
            if changes {
                break;
            }
        }
        if matches!(effect, Some(SqlEffect::Changes { .. })) {
            self.access = Access::Write;
        }
        self.sql = effect;
        self
    }

    /// What the safety check has to see: the statement of a Warehouse call,
    /// and every text of an Eventhouse call.
    fn statements(&self) -> Vec<&str> {
        let mut texts = Vec::new();
        match self.server.kind {
            ServerKind::Warehouse => texts.extend(self.query_text()),
            ServerKind::Eventhouse => {
                for value in self.arguments.values() {
                    collect_texts(value, &mut texts);
                }
                texts.retain(|text| !text.trim().is_empty());
            }
            ServerKind::Core | ServerKind::DataAgent => {}
        }
        texts
    }

    /// Whether the call carries text that can change a warehouse or a KQL
    /// database, or a statement nobody has checked. Such a call is refused:
    /// only a query tab knows whether that connection takes changes.
    pub fn needs_query_tab(&self) -> bool {
        self.holds_command
            || match &self.sql {
                Some(effect) => matches!(effect, SqlEffect::Changes { .. }),
                None => !self.statements().is_empty(),
            }
    }

    /// The text for the query tab, when it is clear which argument holds it.
    pub fn query_text(&self) -> Option<&str> {
        let name = self.tool.sole_text_argument()?;
        self.arguments.get(&name)?.as_str()
    }

    pub fn server(&self) -> &McpServer {
        &self.server
    }

    pub fn tool(&self) -> &McpTool {
        &self.tool
    }

    pub fn access(&self) -> Access {
        self.access
    }

    pub fn sql_effect(&self) -> Option<&SqlEffect> {
        self.sql.as_ref()
    }

    /// The arguments exactly as they will be sent, with characters that
    /// could hide or reorder text written as escapes.
    pub fn arguments_text(&self) -> String {
        let text = serde_json::to_string_pretty(&self.arguments).unwrap_or_default();
        text.chars()
            .map(|c| {
                if is_hidden(c) {
                    format!("\\u{{{:04x}}}", c as u32)
                } else {
                    c.to_string()
                }
            })
            .collect()
    }

    /// Asking a published data agent a question is a plain confirmation: its
    /// one tool answers questions and the approval already shows the text.
    /// A call that carries anything besides the question is not that.
    pub fn needs_typed_name(&self) -> bool {
        self.access == Access::Write && !self.is_question()
    }

    fn is_question(&self) -> bool {
        self.server.kind == ServerKind::DataAgent
            && self.arguments.len() == 1
            && self
                .tool
                .sole_text_argument()
                .is_some_and(|name| self.arguments.contains_key(&name))
    }

    pub fn approve(self, answer: &CallAnswer) -> Result<ApprovedCall, NotApproved> {
        if self.needs_query_tab() {
            return Err(NotApproved::NeedsQueryTab);
        }
        if self.needs_typed_name()
            && !matches!(answer, CallAnswer::TypedTool(typed) if typed.trim() == self.tool.name)
        {
            return Err(NotApproved::ToolNameRequired);
        }
        Ok(ApprovedCall { plan: self })
    }
}

/// A call the user approved. Only [`CallPlan::approve`] makes one, and
/// sending it uses it up, so one approval is one call.
#[derive(Debug)]
pub struct ApprovedCall {
    plan: CallPlan,
}

impl ApprovedCall {
    pub fn server_url(&self) -> &str {
        &self.plan.server.url
    }

    pub(super) fn tool(&self) -> &McpTool {
        &self.plan.tool
    }

    pub(super) fn arguments(&self) -> &Map<String, Value> {
        &self.plan.arguments
    }
}

/// Whether a Warehouse call carries any text besides the one statement that
/// is checked.
fn holds_unchecked_text(tool: &McpTool, arguments: &Map<String, Value>) -> bool {
    let checked = tool.sole_text_argument();
    arguments.iter().any(|(name, value)| {
        let mut texts = Vec::new();
        if !(value.is_string() && checked.as_ref() == Some(name)) {
            collect_texts(value, &mut texts);
        }
        texts.iter().any(|text| !text.trim().is_empty())
    })
}

/// Whether a Warehouse call holds a statement beside the one that is checked.
/// A single name, such as a schema's, is none, unless the argument is meant
/// for a statement: a procedure's name alone runs it.
fn holds_unchecked_statement(tool: &McpTool, arguments: &Map<String, Value>) -> bool {
    let checked = tool.sole_text_argument();
    arguments.iter().any(|(name, value)| {
        !(value.is_string() && checked.as_ref() == Some(name))
            && holds_statement(value, is_for_statements(name))
    })
}

fn is_for_statements(name: &str) -> bool {
    let name = name.to_lowercase();
    ["sql", "query", "statement", "command", "script", "batch"]
        .iter()
        .any(|word| name.contains(word))
}

fn holds_statement(value: &Value, for_statements: bool) -> bool {
    let is_statement = |text: &str| {
        let text = text.trim();
        let one_name = text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']'))
            && !text.contains("--");
        !text.is_empty() && (for_statements || !one_name)
    };
    match value {
        Value::String(text) => is_statement(text),
        Value::Array(list) => list.iter().any(|v| holds_statement(v, for_statements)),
        Value::Object(map) => map.iter().any(|(name, v)| {
            is_statement(name) || holds_statement(v, for_statements || is_for_statements(name))
        }),
        _ => false,
    }
}

/// Every text in `value`, names inside it included.
fn collect_texts<'a>(value: &'a Value, into: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => into.push(text),
        Value::Array(list) => list.iter().for_each(|v| collect_texts(v, into)),
        Value::Object(map) => {
            for (name, v) in map {
                into.push(name);
                collect_texts(v, into);
            }
        }
        _ => {}
    }
}

/// Characters that hide or reorder the text around them.
fn is_hidden(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c,
            '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{e000}'..='\u{e001}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e0fff}')
}

/// Remote text as it may be shown: hidden and reordering characters gone.
pub fn shown_text(text: &str) -> String {
    text.chars().filter(|&c| !is_hidden(c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(description: &str, claims_read_only: bool) -> McpTool {
        McpTool::parse(&json!({
            "name": "delete_item",
            "description": description,
            "inputSchema": {"type":"object","properties":{"id":{"type":"string"}},"required":["id"]},
            "annotations": {"readOnlyHint": claims_read_only}
        }))
        .unwrap()
    }

    fn plan(access: Access) -> CallPlan {
        let args = json!({"id": "x"}).as_object().unwrap().clone();
        CallPlan::new(McpServer::core(), tool("d", true), args, access).unwrap()
    }

    #[test]
    fn a_claim_of_reading_does_not_lower_the_bar() {
        let tools = ReadOnlyTools::default();
        assert_eq!(
            tools.access(&McpServer::core(), &tool("d", true)),
            Access::Write
        );
        assert!(plan(Access::Write).approve(&CallAnswer::Accepted).is_err());
        assert!(
            plan(Access::Write)
                .approve(&CallAnswer::TypedTool("delete".into()))
                .is_err()
        );
        assert!(
            plan(Access::Write)
                .approve(&CallAnswer::TypedTool("delete_item".into()))
                .is_ok()
        );
    }

    #[test]
    fn the_users_choice_ends_when_the_server_changes_the_tool() {
        let mut tools = ReadOnlyTools::default();
        let core = McpServer::core();
        tools.set(&core, &tool("Lists items", true), true);
        assert_eq!(
            tools.access(&core, &tool("Lists items", true)),
            Access::Read
        );
        assert_eq!(
            tools.access(&core, &tool("Deletes items", true)),
            Access::Write
        );
        let mut other = core.clone();
        other.url.push('2');
        assert_eq!(
            tools.access(&other, &tool("Lists items", true)),
            Access::Write
        );
        tools.set(&core, &tool("Lists items", true), false);
        assert_eq!(
            tools.access(&core, &tool("Lists items", true)),
            Access::Write
        );
    }

    fn plan_on(kind: ServerKind, args: Value) -> CallPlan {
        plan_of(kind, args, Access::Read)
    }

    fn plan_of(kind: ServerKind, args: Value, access: Access) -> CallPlan {
        let mut server = McpServer::core();
        server.kind = kind;
        let tool = McpTool::parse(&json!({"name": "run", "inputSchema": {"type": "object",
            "properties": {"text": {"type": "string"}, "other": {"type": "string"}, "rows": {"type": "integer"}},
            "required": ["text"]}}))
        .unwrap();
        CallPlan::new(server, tool, args.as_object().unwrap().clone(), access).unwrap()
    }

    /// Stands in for the app's check: only this text changes something.
    fn check(_: ServerKind, text: &str) -> SqlEffect {
        if text.contains("change") {
            SqlEffect::Changes {
                reason: "it does".into(),
            }
        } else {
            SqlEffect::SelectOnly
        }
    }

    #[test]
    fn text_that_no_check_sees_makes_the_call_a_write() {
        use ServerKind::Warehouse;
        let sql = json!({"text": "SELECT 1", "rows": 5});
        assert_eq!(
            plan_on(Warehouse, sql.clone()).checked(check).access(),
            Access::Read
        );
        // A SELECT does not turn an unmarked tool into a read.
        let unmarked = plan_of(Warehouse, sql, Access::Write).checked(check);
        assert!(unmarked.needs_typed_name() && !unmarked.needs_query_tab());
        let extra = json!({"text": "SELECT 1", "other": "dbo"});
        assert_eq!(
            plan_on(Warehouse, extra).checked(check).access(),
            Access::Write
        );
        for kind in [Warehouse, ServerKind::Eventhouse] {
            let changes = plan_on(kind, json!({"text": "change t"})).checked(check);
            assert_eq!(changes.access(), Access::Write);
        }
    }

    #[test]
    fn text_that_changes_data_is_never_sent() {
        let typed = CallAnswer::TypedTool("run".into());
        use ServerKind::{Core, Eventhouse, Warehouse};
        let refused = |plan: CallPlan| match plan.approve(&typed) {
            Ok(_) => false,
            Err(why) => {
                assert_eq!(why, NotApproved::NeedsQueryTab);
                true
            }
        };
        for kind in [Warehouse, Eventhouse] {
            let read = plan_on(kind, json!({"text": "SELECT 1"}));
            assert_eq!(read.query_text(), Some("SELECT 1"));
            assert!(refused(read.clone()), "nobody checked it");
            assert!(!refused(read.checked(check)));
            assert!(refused(
                plan_on(kind, json!({"text": "change t"})).checked(check)
            ));
            // Neither text is taken for the other.
            for args in [
                json!({"text": "SELECT 1", "other": "change t"}),
                json!({"text": "change t", "other": "SELECT 1"}),
            ] {
                assert!(refused(plan_on(kind, args).checked(check)));
            }
        }
        // A name beside the statement is fine for a tool that only reads. Any
        // other tool could run what the name stands for.
        let named = json!({"text": "SELECT 1", "other": "dbo.close_month"});
        assert!(!refused(plan_on(Warehouse, named.clone()).checked(check)));
        assert!(refused(
            plan_of(Warehouse, named, Access::Write).checked(check)
        ));
        // Fabric's own tools act on items and carry no statement.
        assert!(!refused(
            plan_on(Core, json!({"text": "change t"})).checked(check)
        ));
    }

    #[test]
    fn text_deep_inside_an_argument_counts() {
        let tool = McpTool::parse(&json!({"name": "run", "inputSchema": {"type": "object",
            "properties": {"options": {"type": "object"}}}}))
        .unwrap();
        for options in [json!({"a": [{"b": "change t"}]}), json!({"change t": 1})] {
            let mut server = McpServer::core();
            for kind in [ServerKind::Warehouse, ServerKind::Eventhouse] {
                server.kind = kind;
                let args = json!({"options": options}).as_object().unwrap().clone();
                let plan = CallPlan::new(server.clone(), tool.clone(), args, Access::Read).unwrap();
                assert!(plan.checked(check).needs_query_tab(), "{options}");
            }
        }
    }

    #[test]
    fn a_statement_among_several_arguments_is_found() {
        let holds = |schema: Value, args: Value| {
            let tool = McpTool::parse(&json!({"name": "run", "inputSchema": schema})).unwrap();
            holds_unchecked_statement(&tool, args.as_object().unwrap())
        };
        let text = json!({"type": "string"});
        let two = json!({"type": "object", "properties": {"sql": text, "schema": text},
            "required": ["sql", "schema"]});
        // A procedure's name alone runs it.
        assert!(holds(
            two.clone(),
            json!({"sql": "close_month", "schema": "dbo"})
        ));
        let nested = json!({"type": "object", "properties": {"options": {"type": "object"}}});
        for (options, expected) in [
            (json!({"sql": "close_month"}), true),
            (json!({"schema": "dbo"}), false),
        ] {
            assert_eq!(holds(nested.clone(), json!({"options": options})), expected);
        }
        assert!(holds(two, json!({"sql": "DELETE FROM t", "schema": "dbo"})));
        let names = json!({"type": "object", "properties": {"schema": text, "table": text},
            "required": ["schema", "table"]});
        assert!(!holds(
            names.clone(),
            json!({"schema": "dbo", "table": "[orders]"})
        ));
        assert!(holds(
            names,
            json!({"schema": "dbo", "table": "t; DROP TABLE t"})
        ));
    }

    #[test]
    fn only_a_plain_question_skips_the_typed_name() {
        let needs = |args| {
            let mut plan = plan_on(ServerKind::DataAgent, args);
            plan.access = Access::Write;
            plan.needs_typed_name()
        };
        assert!(!needs(json!({"text": "How many orders?"})));
        assert!(needs(json!({"text": "How many orders?", "other": "x"})));
    }

    #[test]
    fn hidden_characters_are_visible_in_the_approval() {
        let args = json!({"id": "a\u{202e}b"}).as_object().unwrap().clone();
        let plan = CallPlan::new(McpServer::core(), tool("d", false), args, Access::Write).unwrap();
        assert!(plan.arguments_text().contains("a\\u{202e}b"));
        for c in [
            '\u{ad}',
            '\u{61c}',
            '\u{2028}',
            '\u{3164}',
            '\u{fe0f}',
            '\u{e0100}',
        ] {
            assert_eq!(shown_text(&format!("a{c}b")), "ab", "{c:?}");
        }
        assert_eq!(shown_text("a\u{202e}b\u{1b}[31m\n"), "ab[31m\n");
    }
}
