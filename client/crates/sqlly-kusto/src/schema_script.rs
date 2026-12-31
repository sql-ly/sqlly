//! A Kusto database's schema as data: read from the cluster or from CSL
//! script files, and written back as one ordered script that can be run
//! again.
//!
//! The service's own `.show database … schema as csl script` is the main
//! source. What it leaves out is read from the `.show` listings, and
//! anything that is listed but whose definition was not found is kept as
//! [`Unread`], so no caller mistakes "could not read" for "does not exist".

use std::collections::{BTreeMap, BTreeSet};

use sqlly_lang::kql::directives;
use sqlly_lang::kql::lexer::{Token, TokenKind, lex};

use crate::RawTable;
use crate::entity_graph::{Names, references};
use crate::mapping::{Mapping, MappingKind};
use crate::text::{entity, string_literal};

/// What the service writes in place of a secret it will not show.
pub const HIDDEN_SECRET: &str = "*****";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjectKind {
    Table,
    Mapping,
    ExternalTable,
    Function,
    MaterializedView,
    Policy,
    ContinuousExport,
}

impl ObjectKind {
    pub const ALL: [Self; 7] = [
        Self::Table,
        Self::Mapping,
        Self::ExternalTable,
        Self::Function,
        Self::MaterializedView,
        Self::Policy,
        Self::ContinuousExport,
    ];
}

/// What a mapping or policy belongs to. Everything else is the database's.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Owner {
    Database,
    Table(String),
    Column { table: String, column: String },
    MaterializedView(String),
    ExternalTable(String),
}

impl Owner {
    /// The owner as a command names it, in the database called `database`.
    fn command(&self, database: &str) -> String {
        match self {
            Self::Database => format!("database {}", entity(database)),
            Self::Table(t) => format!("table {}", entity(t)),
            Self::Column { table, column } => {
                format!("column {}.{}", entity(table), entity(column))
            }
            Self::MaterializedView(v) => format!("materialized-view {}", entity(v)),
            Self::ExternalTable(t) => format!("external table {}", entity(t)),
        }
    }

    /// The table, view or external table that owns it; `None` for the
    /// database.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Database => None,
            Self::Table(n) | Self::MaterializedView(n) | Self::ExternalTable(n) => Some(n),
            Self::Column { table, .. } => Some(table),
        }
    }

    fn object(&self) -> Option<ObjectKey> {
        let (kind, name) = match self {
            Self::Database => return None,
            Self::Table(n) | Self::Column { table: n, .. } => (ObjectKind::Table, n),
            Self::MaterializedView(n) => (ObjectKind::MaterializedView, n),
            Self::ExternalTable(n) => (ObjectKind::ExternalTable, n),
        };
        Some(ObjectKey::new(kind, name.as_str()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectKey {
    pub kind: ObjectKind,
    pub owner: Owner,
    /// The format of an ingestion mapping (`json`, `csv`); empty otherwise.
    pub format: String,
    pub name: String,
}

impl ObjectKey {
    pub fn new(kind: ObjectKind, name: impl Into<String>) -> Self {
        Self {
            kind,
            owner: Owner::Database,
            format: String::new(),
            name: name.into(),
        }
    }

    pub fn policy(owner: Owner, name: impl Into<String>) -> Self {
        Self {
            kind: ObjectKind::Policy,
            owner,
            format: String::new(),
            name: name.into(),
        }
    }

    /// The object this one disappears with (a policy's table), if any.
    pub fn parent(&self) -> Option<ObjectKey> {
        self.owner.object()
    }

    /// `T.C / retention`, for a list or a comment.
    pub fn display(&self) -> String {
        let mut out = match &self.owner {
            Owner::Database => String::new(),
            Owner::Column { table, column } => format!("{table}.{column} / "),
            other => format!("{} / ", other.name().unwrap_or_default()),
        };
        if !self.format.is_empty() {
            out.push_str(&self.format);
            out.push(' ');
        }
        out.push_str(&self.name);
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// The KQL type (`string`, `long`), never the .NET one.
    pub data_type: String,
    pub docstring: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableDef {
    pub columns: Vec<Column>,
    pub folder: String,
    pub docstring: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionDef {
    /// With the parentheses: `(a:string, b:long = 5)`.
    pub parameters: String,
    /// With the braces.
    pub body: String,
    pub folder: String,
    pub docstring: String,
    pub view: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewDef {
    pub source: String,
    pub source_is_view: bool,
    pub query: String,
    pub folder: String,
    pub docstring: String,
    /// Other properties, name in lower case, value as KQL text.
    pub options: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Definition {
    Table(TableDef),
    Mapping {
        json: String,
    },
    Function(FunctionDef),
    MaterializedView(ViewDef),
    /// Everything after the name.
    ExternalTable {
        tail: String,
    },
    ContinuousExport {
        tail: String,
    },
    /// Everything after the policy's name. `merge` keeps `.alter-merge`.
    Policy {
        merge: bool,
        tail: String,
    },
}

impl Definition {
    pub fn hides_a_secret(&self) -> bool {
        match self {
            Self::Table(_) => false,
            Self::Mapping { json } => json.contains(HIDDEN_SECRET),
            Self::Function(f) => f.body.contains(HIDDEN_SECRET),
            Self::MaterializedView(v) => v.query.contains(HIDDEN_SECRET),
            Self::ExternalTable { tail }
            | Self::ContinuousExport { tail }
            | Self::Policy { tail, .. } => tail.contains(HIDDEN_SECRET),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnreadReason {
    /// The command failed; the server's text.
    Failed(String),
    /// More rows arrived than were kept.
    Truncated,
    /// Text that does not read as a command; its first line.
    Syntax(String),
    /// A command this reader does not know; its first words.
    Unsupported(String),
    /// A command about something that is not one of [`ObjectKind`]'s kinds,
    /// such as an entity group. It hides none of the objects compared here.
    OtherKind(String),
    /// The object is listed, but the script did not define it.
    NotInScript,
}

/// Something that exists, or may exist, and is not in [`Schema::objects`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unread {
    /// `None`: it could be of any kind.
    pub kind: Option<ObjectKind>,
    /// `None`: any number of objects of that kind.
    pub name: Option<String>,
    pub reason: UnreadReason,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Schema {
    /// A database name, or a file or folder name.
    pub label: String,
    pub objects: BTreeMap<ObjectKey, Definition>,
    pub unread: Vec<Unread>,
    /// Commands that grant access, as written. Listed, never compared or
    /// deployed: they name people of one cluster.
    pub principals: Vec<String>,
    /// Details of an object that no command here can set.
    pub notes: Vec<String>,
}

impl Schema {
    pub fn is_complete(&self) -> bool {
        self.unread.is_empty()
    }

    /// Whether `key` could exist although it is not in [`Self::objects`].
    pub fn may_hide(&self, key: &ObjectKey) -> bool {
        self.unread.iter().any(|u| {
            if matches!(u.reason, UnreadReason::OtherKind(_)) {
                return false;
            }
            let name_fits = |name: &str| match &u.name {
                None => true,
                Some(unread) => unread == name,
            };
            let kind_fits = u.kind.is_none_or(|kind| kind == key.kind);
            if kind_fits && name_fits(&key.name) {
                return true;
            }
            // An unread table hides its mappings and policies as well.
            key.parent().is_some_and(|parent| {
                u.name.is_some() && u.kind == Some(parent.kind) && name_fits(&parent.name)
            })
        })
    }

    pub fn names(&self) -> Names {
        let mut names = Names::default();
        for key in self.objects.keys() {
            match key.kind {
                ObjectKind::Table => names.tables.insert(key.name.clone()),
                ObjectKind::Function => names.functions.insert(key.name.clone()),
                ObjectKind::MaterializedView => names.views.insert(key.name.clone()),
                ObjectKind::ExternalTable => names.external_tables.insert(key.name.clone()),
                _ => false,
            };
        }
        names
    }

    /// Every command of `text`, added in order: a later one changes what an
    /// earlier one defined, as it would on the cluster.
    pub fn read_script(&mut self, text: &str) {
        let (commands, problem) = split_commands(text);
        for command in commands {
            self.read_command(&command);
        }
        if let Some(line) = problem {
            self.unread.push(Unread {
                kind: None,
                name: None,
                reason: UnreadReason::Syntax(line),
            });
        }
    }

    /// The schema that script files describe together, in any order: a
    /// command that builds on another file's object is tried again once every
    /// file was read. A file that could not be read makes it incomplete.
    pub fn from_files(label: String, files: &[(String, Result<String, String>)]) -> Self {
        let mut schema = Self {
            label,
            ..Self::default()
        };
        let mut later = Vec::new();
        for (name, text) in files {
            let unread = |reason| Unread {
                kind: None,
                name: None,
                reason,
            };
            match text {
                Err(message) => schema
                    .unread
                    .push(unread(UnreadReason::Failed(format!("{name}: {message}")))),
                Ok(text) => {
                    let (commands, problem) = split_commands(text);
                    for command in commands {
                        if parse_command(&mut Cursor::new(&command), &mut schema).is_none() {
                            later.push(command);
                        }
                    }
                    if let Some(line) = problem {
                        schema
                            .unread
                            .push(unread(UnreadReason::Syntax(format!("{name}: {line}"))));
                    }
                }
            }
        }
        for command in later {
            schema.read_command(&command);
        }
        schema
    }

    fn read_command(&mut self, command: &str) {
        let mut cursor = Cursor::new(command);
        if parse_command(&mut cursor, self).is_none() {
            let (kind, name) = cursor.about.clone();
            let reason = if cursor.other_kind {
                UnreadReason::OtherKind(head(command))
            } else {
                UnreadReason::Unsupported(head(command))
            };
            self.unread.push(Unread { kind, name, reason });
        }
    }
}

/// The first line of `text`, short enough for a list.
fn head(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default().trim();
    let mut out: String = line.chars().take(100).collect();
    if line.chars().count() > 100 {
        out.push('…');
    }
    out
}

// ---- reading commands --------------------------------------------------------

/// First words of the management commands a script can hold. A line that
/// starts with a dot and anything else (`.T` after `database('d')`) goes on
/// with the command above it.
const VERBS: &[&str] = &[
    "add", "alter", "append", "attach", "cancel", "clear", "create", "delete", "detach", "disable",
    "drop", "enable", "execute", "export", "ingest", "merge", "move", "purge", "rename", "replace",
    "save", "set", "show", "undo",
];

/// The commands of a script, without the comments between them, and the first
/// line of a part that never closed its quotes or brackets. That part may
/// have swallowed other commands, so its presence makes the script unread.
pub fn split_commands(text: &str) -> (Vec<String>, Option<String>) {
    let normalized = directives::normalize(text);
    let text: &str = &normalized;
    let tokens: Vec<Token> = lex(text)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    let mut starts: Vec<usize> = Vec::new();
    let mut depth = 0i32;
    let mut broken = false;
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                broken |= depth == 0;
                depth = (depth - 1).max(0);
            }
            TokenKind::Unknown => broken = true,
            TokenKind::Dot if depth == 0 => {
                let verb = tokens
                    .get(i + 1)
                    .filter(|next| next.kind == TokenKind::Ident && next.start == token.end)
                    .map(|next| next.text(text).to_ascii_lowercase());
                let before = &text[..token.start];
                let line = before.rsplit('\n').next().unwrap_or_default();
                let opens = line.trim().is_empty() || before.trim_end().ends_with("<|");
                if opens && verb.is_some_and(|v| VERBS.contains(&v.as_str())) {
                    starts.push(i);
                }
            }
            _ => {}
        }
    }
    broken |= depth != 0;
    let mut commands = Vec::new();
    // Text before the first command is not a command, unless it is nothing.
    let first = starts.first().copied().unwrap_or(tokens.len());
    let stray = (first > 0).then(|| head(&text[tokens[0].start..]));
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).copied().unwrap_or(tokens.len());
        while end > start + 1 && tokens[end - 1].kind == TokenKind::Semicolon {
            end -= 1;
        }
        commands.push(text[tokens[start].start..tokens[end - 1].end].to_string());
    }
    let problem = stray.or_else(|| {
        broken.then(|| head(commands.last().map_or(text, |last: &String| last.as_str())))
    });
    (commands, problem)
}

/// Reads one command's tokens left to right.
struct Cursor<'a> {
    src: &'a str,
    tokens: Vec<Token>,
    at: usize,
    /// What the command turned out to be about, for a report when the rest
    /// cannot be read.
    about: (Option<ObjectKind>, Option<String>),
    other_kind: bool,
}

impl<'a> Cursor<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            tokens: lex(src)
                .into_iter()
                .filter(|t| !t.kind.is_trivia())
                .collect(),
            at: 0,
            about: (None, None),
            other_kind: false,
        }
    }

    fn kind(&self) -> Option<TokenKind> {
        self.tokens.get(self.at).map(|t| t.kind)
    }

    fn eat(&mut self, kind: TokenKind) -> Option<()> {
        (self.kind()? == kind).then(|| self.at += 1)
    }

    fn eat_op(&mut self, op: &str) -> Option<()> {
        let token = self.tokens.get(self.at)?;
        (token.text(self.src) == op).then(|| self.at += 1)
    }

    /// A lower-cased word with its hyphens: `create-or-alter`.
    fn word(&mut self) -> Option<String> {
        let first = self.tokens.get(self.at)?;
        if first.kind != TokenKind::Ident {
            return None;
        }
        let mut end = first.end;
        let start = first.start;
        self.at += 1;
        while let (Some(hyphen), Some(next)) =
            (self.tokens.get(self.at), self.tokens.get(self.at + 1))
        {
            if hyphen.text(self.src) != "-"
                || hyphen.start != end
                || next.kind != TokenKind::Ident
                || next.start != hyphen.end
            {
                break;
            }
            end = next.end;
            self.at += 2;
        }
        Some(self.src[start..end].to_ascii_lowercase())
    }

    /// Takes the next word when it is `wanted`.
    fn eat_word(&mut self, wanted: &str) -> bool {
        let back = self.at;
        if self.word().as_deref() == Some(wanted) {
            return true;
        }
        self.at = back;
        false
    }

    /// A plain, bracketed or quoted name.
    fn name(&mut self) -> Option<String> {
        let token = self.tokens.get(self.at)?;
        match token.kind {
            TokenKind::Ident => {
                self.at += 1;
                Some(token.text(self.src).to_string())
            }
            TokenKind::String => {
                let name = unquote(token.text(self.src))?;
                self.at += 1;
                Some(name)
            }
            TokenKind::LBracket => {
                let name = self
                    .tokens
                    .get(self.at + 1)
                    .filter(|t| t.kind == TokenKind::String)
                    .and_then(|t| unquote(t.text(self.src)))?;
                (self.tokens.get(self.at + 2)?.kind == TokenKind::RBracket)
                    .then(|| self.at += 3)?;
                Some(name)
            }
            _ => None,
        }
    }

    /// `a.b.c` as its parts.
    fn dotted(&mut self) -> Option<Vec<String>> {
        let mut parts = vec![self.name()?];
        while self.eat(TokenKind::Dot).is_some() {
            parts.push(self.name()?);
        }
        Some(parts)
    }

    /// The text from here to the end.
    fn rest(&self) -> &'a str {
        self.tokens
            .get(self.at)
            .map_or("", |t| self.src[t.start..].trim())
    }

    /// One bracketed group, brackets included.
    fn group(&mut self, open: TokenKind) -> Option<&'a str> {
        let first = self.tokens.get(self.at).filter(|t| t.kind == open)?;
        let start = first.start;
        let mut depth = 0i32;
        while let Some(token) = self.tokens.get(self.at) {
            self.at += 1;
            depth += match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => -1,
                _ => 0,
            };
            if depth == 0 {
                return Some(&self.src[start..token.end]);
            }
        }
        None
    }

    /// `with (a = 1, b = 'x')` when it is next; names in lower case, values
    /// as written.
    fn properties(&mut self) -> Option<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        if !self.eat_word("with") {
            return Some(out);
        }
        self.eat(TokenKind::LParen)?;
        loop {
            if self.eat(TokenKind::RParen).is_some() {
                return Some(out);
            }
            let name = self.name()?.to_ascii_lowercase();
            self.eat_op("=")?;
            let start = self.tokens.get(self.at)?.start;
            let mut end = start;
            let mut depth = 0i32;
            while let Some(token) = self.tokens.get(self.at) {
                match token.kind {
                    TokenKind::Comma if depth == 0 => break,
                    TokenKind::RParen if depth == 0 => break,
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                    TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
                    _ => {}
                }
                end = token.end;
                self.at += 1;
            }
            out.insert(name, self.src[start..end].to_string());
            // A comma or the closing bracket, which the loop's top takes.
            let _ = self.eat(TokenKind::Comma);
        }
    }

    /// `(a:string, ['b']:long)`
    fn columns(&mut self) -> Option<Vec<Column>> {
        self.eat(TokenKind::LParen)?;
        let mut out = Vec::new();
        loop {
            if self.eat(TokenKind::RParen).is_some() {
                return Some(out);
            }
            let name = self.name()?;
            self.eat_op(":")?;
            // `System.String` is three tokens.
            let data_type = self.dotted()?.join(".");
            out.push(Column {
                name,
                data_type: kql_type(&data_type),
                docstring: String::new(),
            });
            if self.eat(TokenKind::Comma).is_none() && self.kind() != Some(TokenKind::RParen) {
                return None;
            }
        }
    }

    /// Adjacent string literals read as one, which is how long mappings and
    /// policies are written.
    fn strings(&mut self) -> Option<String> {
        let mut out = unquote(self.tokens.get(self.at)?.text(self.src))?;
        self.at += 1;
        while let Some(token) = self
            .tokens
            .get(self.at)
            .filter(|t| t.kind == TokenKind::String)
        {
            out.push_str(&unquote(token.text(self.src))?);
            self.at += 1;
        }
        Some(out)
    }

    fn at_end(&self) -> bool {
        self.at >= self.tokens.len()
    }
}

/// The value of a KQL string literal.
pub(crate) fn unquote(literal: &str) -> Option<String> {
    let s = literal.strip_prefix(['h', 'H']).unwrap_or(literal);
    for fence in ["```", "~~~"] {
        if let Some(body) = s.strip_prefix(fence) {
            return Some(body.strip_suffix(fence)?.to_string());
        }
    }
    let (verbatim, s) = match s.strip_prefix('@') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let quote = s.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let body = s[1..].strip_suffix(quote)?;
    if verbatim {
        let doubled: String = [quote, quote].iter().collect();
        return Some(body.replace(&doubled, &quote.to_string()));
    }
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
            }
            other => out.push(other),
        }
    }
    Some(out)
}

/// The KQL name of a type, also when written as .NET or by an old alias.
pub fn kql_type(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    match lower.strip_prefix("system.").unwrap_or(&lower) {
        "int64" => "long",
        "int32" => "int",
        "double" => "real",
        "date" => "datetime",
        "time" => "timespan",
        "uuid" | "uniqueid" => "guid",
        "object" => "dynamic",
        "boolean" | "sbyte" => "bool",
        "data.sqltypes.sqldecimal" => "decimal",
        other => other,
    }
    .to_string()
}

fn text_property(properties: &mut BTreeMap<String, String>, name: &str) -> String {
    properties
        .remove(name)
        .map(|raw| unquote(&raw).unwrap_or(raw))
        .unwrap_or_default()
}

/// View properties that only matter while a view is first filled.
const FILL_PROPERTIES: &[&str] = &[
    "backfill",
    "effectivedatetime",
    "updateextentscreationtime",
    "concurrency",
    "maxsourcerecordsforsingleingest",
];

/// Adds one command to `schema`; `None` when it cannot be read.
fn parse_command(c: &mut Cursor<'_>, schema: &mut Schema) -> Option<()> {
    c.eat(TokenKind::Dot)?;
    let verb = c.word()?;
    match verb.as_str() {
        // The commands inside an `.execute` were split out on their own.
        "show" | "execute" => return Some(()),
        "add" | "set" => {
            schema.principals.push(c.src.to_string());
            return Some(());
        }
        "create" | "create-merge" | "create-or-alter" | "alter" | "alter-merge" => {}
        _ => return None,
    }
    let merge = verb.ends_with("-merge");
    while c.eat_word("async") || c.eat_word("ifnotexists") {}
    match c.word()?.as_str() {
        "table" => {
            c.about.0 = Some(ObjectKind::Table);
            let name = c.dotted()?.pop()?;
            c.about.1 = Some(name.clone());
            if c.kind() == Some(TokenKind::LParen) {
                return parse_table(c, schema, name, merge);
            }
            let owner = Owner::Table(name.clone());
            match c.word()?.as_str() {
                "ingestion" => parse_mapping(c, schema, owner)?,
                "policy" => parse_policy(c, schema, owner, merge)?,
                "folder" => table_edit(schema, &name)?.folder = c.strings()?,
                "docstring" => table_edit(schema, &name)?.docstring = c.strings()?,
                "column-docstrings" => {
                    let table = table_edit(schema, &name)?;
                    c.eat(TokenKind::LParen)?;
                    while c.eat(TokenKind::RParen).is_none() {
                        let column = c.name()?;
                        c.eat_op(":")?;
                        let text = c.strings()?;
                        if let Some(found) = table.columns.iter_mut().find(|x| x.name == column) {
                            found.docstring = text;
                        }
                        let _ = c.eat(TokenKind::Comma);
                    }
                }
                _ => return None,
            }
        }
        // `.alter tables (['T']) policy restricted_view_access True`, which is
        // how the service scripts that policy for a single table too.
        "tables" if c.eat(TokenKind::LParen).is_some() => {
            c.about.0 = Some(ObjectKind::Policy);
            let mut tables = vec![c.dotted()?.pop()?];
            while c.eat(TokenKind::Comma).is_some() {
                tables.push(c.dotted()?.pop()?);
            }
            c.eat(TokenKind::RParen)?;
            c.eat_word("policy").then_some(())?;
            let policy = c.at;
            for table in tables {
                c.at = policy;
                parse_policy(c, schema, Owner::Table(table), merge)?;
            }
        }
        "tables" => {
            c.about.0 = Some(ObjectKind::Table);
            let mut tables = Vec::new();
            loop {
                let name = c.dotted()?.pop()?;
                tables.push((name, c.columns()?));
                if c.eat(TokenKind::Comma).is_none() {
                    break;
                }
            }
            let mut properties = c.properties()?;
            let folder = text_property(&mut properties, "folder");
            let docstring = text_property(&mut properties, "docstring");
            c.at_end().then_some(())?;
            for (name, columns) in tables {
                let table = TableDef {
                    columns,
                    folder: folder.clone(),
                    docstring: docstring.clone(),
                };
                add_table(schema, name, table, merge);
            }
        }
        "function" => {
            c.about.0 = Some(ObjectKind::Function);
            let mut properties = c.properties()?;
            let name = c.name()?;
            c.about.1 = Some(name.clone());
            let key = ObjectKey::new(ObjectKind::Function, name);
            if c.kind() != Some(TokenKind::LParen) {
                let edit = c.word()?;
                let text = c.strings()?;
                let Definition::Function(function) = schema.objects.get_mut(&key)? else {
                    return None;
                };
                match edit.as_str() {
                    "folder" => function.folder = text,
                    "docstring" => function.docstring = text,
                    _ => return None,
                }
                return Some(());
            }
            let parameters = c.group(TokenKind::LParen)?.to_string();
            let body = c.group(TokenKind::LBrace)?.to_string();
            c.at_end().then_some(())?;
            let function = FunctionDef {
                parameters,
                body,
                folder: text_property(&mut properties, "folder"),
                docstring: text_property(&mut properties, "docstring"),
                view: text_property(&mut properties, "view").eq_ignore_ascii_case("true"),
            };
            schema.objects.insert(key, Definition::Function(function));
        }
        "materialized-view" => {
            c.about.0 = Some(ObjectKind::MaterializedView);
            let mut options = c.properties()?;
            let name = c.name()?;
            c.about.1 = Some(name.clone());
            match c.word()?.as_str() {
                "policy" => {
                    parse_policy(c, schema, Owner::MaterializedView(name), merge)?;
                }
                "on" => {
                    let source_is_view = match c.word()?.as_str() {
                        "table" => false,
                        "materialized-view" => true,
                        _ => return None,
                    };
                    let start = c.at;
                    let mut source = c.dotted()?.pop()?;
                    if c.kind() != Some(TokenKind::LBrace) {
                        // The service scripts `on table my table {`, without
                        // the quotes the name needs.
                        while c.kind()? != TokenKind::LBrace {
                            c.at += 1;
                        }
                        let (first, last) = (c.tokens.get(start)?, c.tokens.get(c.at - 1)?);
                        source = c.src[first.start..last.end].to_string();
                    }
                    let group = c.group(TokenKind::LBrace)?;
                    c.at_end().then_some(())?;
                    options.retain(|name, _| !FILL_PROPERTIES.contains(&name.as_str()));
                    let view = ViewDef {
                        source,
                        source_is_view,
                        query: group[1..group.len() - 1].trim().to_string(),
                        folder: text_property(&mut options, "folder"),
                        docstring: text_property(&mut options, "docstring"),
                        options,
                    };
                    schema.objects.insert(
                        ObjectKey::new(ObjectKind::MaterializedView, name),
                        Definition::MaterializedView(view),
                    );
                }
                edit @ ("folder" | "docstring") => {
                    let text = c.strings()?;
                    let key = ObjectKey::new(ObjectKind::MaterializedView, name);
                    let Definition::MaterializedView(view) = schema.objects.get_mut(&key)? else {
                        return None;
                    };
                    if edit == "folder" {
                        view.folder = text;
                    } else {
                        view.docstring = text;
                    }
                }
                _ => return None,
            }
        }
        "external" => {
            c.about.0 = Some(ObjectKind::ExternalTable);
            c.eat_word("table").then_some(())?;
            let name = c.name()?;
            c.about.1 = Some(name.clone());
            if c.kind() == Some(TokenKind::LParen) {
                let tail = c.rest().to_string();
                schema.objects.insert(
                    ObjectKey::new(ObjectKind::ExternalTable, name),
                    Definition::ExternalTable { tail },
                );
                return Some(());
            }
            let owner = Owner::ExternalTable(name);
            match c.word()?.as_str() {
                "policy" => parse_policy(c, schema, owner, merge)?,
                "mapping" => add_mapping(c, schema, owner, String::new())?,
                format => {
                    c.eat_word("mapping").then_some(())?;
                    add_mapping(c, schema, owner, format.to_string())?;
                }
            }
        }
        "continuous-export" => {
            c.about.0 = Some(ObjectKind::ContinuousExport);
            let name = c.name()?;
            c.about.1 = Some(name.clone());
            let tail = c.rest().to_string();
            schema.objects.insert(
                ObjectKey::new(ObjectKind::ContinuousExport, name),
                Definition::ContinuousExport { tail },
            );
        }
        "database" => {
            // The script the service writes leaves the name out:
            // `.alter database policy retention …`.
            let named = c.at;
            c.name()?;
            let mut clause = c.word()?;
            if !matches!(clause.as_str(), "policy" | "ingestion") {
                c.at = named;
                clause = c.word()?;
            }
            match clause.as_str() {
                "policy" => parse_policy(c, schema, Owner::Database, merge)?,
                "ingestion" => parse_mapping(c, schema, Owner::Database)?,
                _ => return None,
            }
        }
        "column" => {
            let mut path = c.dotted()?;
            let column = path.pop()?;
            let table = path.pop()?;
            c.about = (Some(ObjectKind::Table), Some(table.clone()));
            c.eat_word("policy").then_some(())?;
            parse_policy(c, schema, Owner::Column { table, column }, merge)?;
        }
        _ => {
            c.other_kind = true;
            return None;
        }
    }
    Some(())
}

fn table_edit<'s>(schema: &'s mut Schema, name: &str) -> Option<&'s mut TableDef> {
    match schema
        .objects
        .get_mut(&ObjectKey::new(ObjectKind::Table, name))?
    {
        Definition::Table(table) => Some(table),
        _ => None,
    }
}

fn parse_table(c: &mut Cursor<'_>, schema: &mut Schema, name: String, merge: bool) -> Option<()> {
    let columns = c.columns()?;
    let mut properties = c.properties()?;
    c.at_end().then_some(())?;
    let table = TableDef {
        columns,
        folder: text_property(&mut properties, "folder"),
        docstring: text_property(&mut properties, "docstring"),
    };
    add_table(schema, name, table, merge);
    Some(())
}

/// A merge adds the columns the table does not have yet; anything else
/// defines the table anew.
fn add_table(schema: &mut Schema, name: String, table: TableDef, merge: bool) {
    let key = ObjectKey::new(ObjectKind::Table, name);
    if merge && let Some(Definition::Table(known)) = schema.objects.get_mut(&key) {
        for column in table.columns {
            if !known.columns.iter().any(|c| c.name == column.name) {
                known.columns.push(column);
            }
        }
        if !table.folder.is_empty() {
            known.folder = table.folder;
        }
        if !table.docstring.is_empty() {
            known.docstring = table.docstring;
        }
        return;
    }
    schema.objects.insert(key, Definition::Table(table));
}

fn parse_mapping(c: &mut Cursor<'_>, schema: &mut Schema, owner: Owner) -> Option<()> {
    let format = c.word()?;
    c.eat_word("mapping").then_some(())?;
    add_mapping(c, schema, owner, format)
}

fn add_mapping(
    c: &mut Cursor<'_>,
    schema: &mut Schema,
    owner: Owner,
    format: String,
) -> Option<()> {
    let name = c.name()?;
    let key = ObjectKey {
        kind: ObjectKind::Mapping,
        owner,
        format,
        name,
    };
    // The service pads the JSON with line breaks, which would be scripted as
    // `\r\n`. Space around a JSON text means nothing.
    let json = c.strings()?.trim().to_string();
    schema.objects.insert(key, Definition::Mapping { json });
    Some(())
}

fn parse_policy(c: &mut Cursor<'_>, schema: &mut Schema, owner: Owner, merge: bool) -> Option<()> {
    let name = c.word()?;
    let key = ObjectKey::policy(owner, name);
    // Two merges of one policy add up on the cluster; here they do not.
    if merge && schema.objects.contains_key(&key) {
        c.about = (Some(ObjectKind::Policy), Some(key.name));
        return None;
    }
    let tail = c.rest().to_string();
    schema
        .objects
        .insert(key, Definition::Policy { merge, tail });
    Some(())
}

// ---- reading a database ------------------------------------------------------

/// The reads behind [`from_database`], to be run in the database itself.
pub mod commands {
    use crate::text::entity;

    pub fn script(database: &str) -> String {
        format!(".show database {} schema as csl script", entity(database))
    }
    /// The script has the mappings of each table, but not the database's own.
    pub fn mappings(database: &str) -> String {
        format!(".show database {} ingestion mappings", entity(database))
    }
    pub const TABLES: &str = ".show tables";
    pub const FUNCTIONS: &str = ".show functions";
    pub const VIEWS: &str = ".show materialized-views";
    pub const EXTERNAL_TABLES: &str = ".show external tables";
    pub const EXPORTS: &str = ".show continuous-exports";
}

/// Results of [`commands`]; an error holds the server's text.
#[derive(Clone, Debug)]
pub struct DatabaseReads {
    pub script: Result<RawTable, String>,
    pub tables: Result<RawTable, String>,
    pub mappings: Result<RawTable, String>,
    pub functions: Result<RawTable, String>,
    pub views: Result<RawTable, String>,
    pub external_tables: Result<RawTable, String>,
    pub exports: Result<RawTable, String>,
}

pub fn from_database(database: &str, reads: &DatabaseReads) -> Schema {
    let mut schema = Schema {
        label: database.to_string(),
        ..Schema::default()
    };
    if let Some(table) = accept(&mut schema, None, &reads.script) {
        for row in 0..table.rows.len() {
            // One command per row today; one text with all of them reads the
            // same way.
            let text = table
                .text(row, &["DatabaseSchemaScript", "Script"])
                .or_else(|| match table.rows[row].first() {
                    Some(sqlly_core::CellValue::String(s)) => Some(s.clone()),
                    _ => None,
                });
            if let Some(text) = text {
                schema.read_script(&text);
            }
        }
    }
    let kind = ObjectKind::Table;
    if let Some(table) = accept(&mut schema, Some(kind), &reads.tables) {
        for row in 0..table.rows.len() {
            if let Some(name) = table.text(row, &["TableName"]) {
                missing(&mut schema, kind, name);
            }
        }
    }
    let kind = ObjectKind::Mapping;
    if let Some(table) = accept(&mut schema, Some(kind), &reads.mappings) {
        for row in 0..table.rows.len() {
            // Those of a table are listed too, and are in the script.
            if table.text(row, &["Table"]).is_some() {
                continue;
            }
            let Some(name) = table.text(row, &["Name"]) else {
                continue;
            };
            match mapping_from_row(table, row) {
                Some((format, json)) => {
                    let key = ObjectKey {
                        kind,
                        owner: Owner::Database,
                        format,
                        name,
                    };
                    schema
                        .objects
                        .entry(key)
                        .or_insert(Definition::Mapping { json });
                }
                None => schema.unread.push(Unread {
                    kind: Some(kind),
                    name: Some(name),
                    reason: UnreadReason::NotInScript,
                }),
            }
        }
    }
    let kind = ObjectKind::ExternalTable;
    if let Some(table) = accept(&mut schema, Some(kind), &reads.external_tables) {
        for row in 0..table.rows.len() {
            if let Some(name) = table.text(row, &["TableName", "Name"]) {
                missing(&mut schema, kind, name);
            }
        }
    }
    let kind = ObjectKind::Function;
    if let Some(table) = accept(&mut schema, Some(kind), &reads.functions) {
        for row in 0..table.rows.len() {
            let Some(name) = table.text(row, &["Name"]) else {
                continue;
            };
            let key = ObjectKey::new(kind, name.clone());
            if schema.objects.contains_key(&key) {
                continue;
            }
            match function_from_row(table, row) {
                Some(function) => {
                    schema.objects.insert(key, Definition::Function(function));
                }
                None => missing(&mut schema, kind, name),
            }
        }
    }
    let kind = ObjectKind::MaterializedView;
    if let Some(table) = accept(&mut schema, Some(kind), &reads.views) {
        let views: BTreeSet<String> = (0..table.rows.len())
            .filter_map(|row| table.text(row, &["Name"]))
            .collect();
        for row in 0..table.rows.len() {
            let Some(name) = table.text(row, &["Name"]) else {
                continue;
            };
            if table.boolean(row, &["IsEnabled"]) == Some(false) {
                schema.notes.push(format!("{name}: IsEnabled = false"));
            }
            let key = ObjectKey::new(kind, name.clone());
            if schema.objects.contains_key(&key) {
                continue;
            }
            match view_from_row(table, row, &views) {
                Some(view) => {
                    schema
                        .objects
                        .insert(key, Definition::MaterializedView(view));
                }
                None => missing(&mut schema, kind, name),
            }
        }
    }
    let kind = ObjectKind::ContinuousExport;
    if let Some(table) = accept(&mut schema, Some(kind), &reads.exports) {
        for row in 0..table.rows.len() {
            let Some(name) = table.text(row, &["Name"]) else {
                continue;
            };
            let key = ObjectKey::new(kind, name.clone());
            if schema.objects.contains_key(&key) {
                continue;
            }
            match export_from_row(table, row) {
                Some((tail, left_out)) => {
                    schema
                        .objects
                        .insert(key, Definition::ContinuousExport { tail });
                    if !left_out.is_empty() {
                        schema
                            .notes
                            .push(format!("{name}: {}", left_out.join(", ")));
                    }
                }
                None => missing(&mut schema, kind, name),
            }
        }
    }
    schema
}

/// The table of a read, with a failure or a cut-off result noted as unread.
fn accept<'t>(
    schema: &mut Schema,
    kind: Option<ObjectKind>,
    read: &'t Result<RawTable, String>,
) -> Option<&'t RawTable> {
    let mut unread = |reason| {
        schema.unread.push(Unread {
            kind,
            name: None,
            reason,
        });
    };
    match read {
        Ok(table) => {
            if table.truncated {
                unread(UnreadReason::Truncated);
            }
            Some(table)
        }
        Err(message) => {
            unread(UnreadReason::Failed(message.clone()));
            None
        }
    }
}

/// Notes `name` as unread unless its definition was found.
fn missing(schema: &mut Schema, kind: ObjectKind, name: String) {
    let known = schema
        .objects
        .contains_key(&ObjectKey::new(kind, name.clone()));
    let noted = schema
        .unread
        .iter()
        .any(|u| u.kind == Some(kind) && u.name.as_deref() == Some(name.as_str()));
    if !known && !noted {
        schema.unread.push(Unread {
            kind: Some(kind),
            name: Some(name),
            reason: UnreadReason::NotInScript,
        });
    }
}

/// Format and JSON of a listed mapping. `None` when the listing left out what
/// fills a column, as it does with an Avro path and a CSV transform.
fn mapping_from_row(table: &RawTable, row: usize) -> Option<(String, String)> {
    let format = table.text(row, &["Kind"])?.to_ascii_lowercase();
    let kind = MappingKind::ALL
        .into_iter()
        .find(|kind| kind.keyword() == format)?;
    let mapping = Mapping::parse(kind, &table.text(row, &["Mapping"])?)?;
    let whole = !mapping.issues(None).iter().any(|issue| issue.is_fatal());
    whole.then(|| (format, mapping.to_json().to_string()))
}

fn function_from_row(table: &RawTable, row: usize) -> Option<FunctionDef> {
    Some(FunctionDef {
        parameters: table.text(row, &["Parameters"])?,
        body: table.text(row, &["Body"])?,
        folder: table.text(row, &["Folder"]).unwrap_or_default(),
        docstring: table.text(row, &["DocString"]).unwrap_or_default(),
        view: false,
    })
}

fn view_from_row(table: &RawTable, row: usize, views: &BTreeSet<String>) -> Option<ViewDef> {
    let source = table.text(row, &["SourceTable"])?;
    let mut options = BTreeMap::new();
    if table.boolean(row, &["AutoUpdateSchema"]) == Some(true) {
        options.insert("autoupdateschema".to_string(), "true".to_string());
    }
    if let Some(lookback) = table
        .text(row, &["Lookback"])
        .and_then(|t| timespan_seconds(&t))
        .filter(|seconds| *seconds > 0.0)
    {
        options.insert("lookback".to_string(), timespan_literal(lookback));
    }
    if let Some(column) = table.text(row, &["LookbackColumn"]) {
        options.insert("lookback_column".to_string(), string_literal(&column));
    }
    Some(ViewDef {
        source_is_view: views.contains(&source),
        source,
        query: table.text(row, &["Query"])?,
        folder: table.text(row, &["Folder"]).unwrap_or_default(),
        docstring: table.text(row, &["DocString"]).unwrap_or_default(),
        options,
    })
}

/// Continuous-export properties `.create-or-alter continuous-export` takes.
const EXPORT_PROPERTIES: &[&str] = &[
    "sizeLimit",
    "distributed",
    "distribution",
    "distributionKind",
    "parquetRowGroupSize",
    "managedIdentity",
];

/// The text after the export's name, and properties it leaves out.
fn export_from_row(table: &RawTable, row: usize) -> Option<(String, Vec<String>)> {
    let query = table.text(row, &["Query"])?;
    let target = table.text(row, &["ExternalTableName"])?;
    let mut tail = String::new();
    if let Some(serde_json::Value::Array(scoped)) = table.json(row, &["CursorScopedTables"]) {
        let tables: Option<Vec<String>> = scoped
            .iter()
            .map(|t| {
                // Listed as `['Database'].['Table']`.
                let name = Cursor::new(t.as_str()?).dotted()?.pop()?;
                Some(entity(&name))
            })
            .collect();
        let tables = tables?;
        if !tables.is_empty() {
            tail.push_str(&format!("over ({}) ", tables.join(", ")));
        }
    }
    tail.push_str(&format!("to table {}\n", entity(&target)));
    let mut properties = Vec::new();
    for (column, property) in [
        ("IntervalBetweenRuns", "intervalBetweenRuns"),
        ("ForcedLatency", "forcedLatency"),
    ] {
        if let Some(seconds) = table
            .text(row, &[column])
            .and_then(|t| timespan_seconds(&t))
            .filter(|seconds| *seconds > 0.0)
        {
            properties.push(format!("{property} = {}", timespan_literal(seconds)));
        }
    }
    let mut left_out = Vec::new();
    if let Some(serde_json::Value::Object(set)) = table.json(row, &["ExportProperties"]) {
        for (name, value) in set {
            let value = match value {
                serde_json::Value::Null => continue,
                serde_json::Value::String(s) if s.is_empty() => continue,
                serde_json::Value::String(s) => string_literal(&s),
                other => other.to_string(),
            };
            match EXPORT_PROPERTIES
                .iter()
                .find(|p| p.eq_ignore_ascii_case(&name))
            {
                Some(property) => properties.push(format!("{property} = {value}")),
                None => left_out.push(format!("{name} = {value}")),
            }
        }
    }
    if table.boolean(row, &["IsDisabled"]) == Some(true) {
        properties.push("isDisabled = true".to_string());
    }
    if !properties.is_empty() {
        tail.push_str(&format!("with ({})\n", properties.join(", ")));
    }
    tail.push_str("<| ");
    tail.push_str(&query);
    Some((tail, left_out))
}

/// The external table an export writes to, and its query, from the text after
/// the export's name.
pub(crate) fn export_parts(tail: &str) -> Option<(String, &str)> {
    let mut c = Cursor::new(tail);
    if c.eat_word("over") {
        c.group(TokenKind::LParen)?;
    }
    (c.eat_word("to") && c.eat_word("table")).then_some(())?;
    let target = c.name()?;
    c.properties()?;
    c.eat_op("<")?;
    c.eat(TokenKind::Pipe)?;
    Some((target, c.rest()))
}

/// Whether an export's text, after its name, creates it turned off. One that
/// cannot be read counts as on.
pub(crate) fn export_is_off(tail: &str) -> bool {
    let read = || {
        let mut c = Cursor::new(tail);
        if c.eat_word("over") {
            c.group(TokenKind::LParen)?;
        }
        (c.eat_word("to") && c.eat_word("table")).then_some(())?;
        c.name()?;
        c.properties()?.remove("isdisabled")
    };
    read().is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

/// Seconds in a timespan written as `d.hh:mm:ss.fffffff` or `10d`.
pub fn timespan_seconds(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.contains(':') {
        let (sign, text) = match text.strip_prefix('-') {
            Some(rest) => (-1.0, rest),
            None => (1.0, text),
        };
        let mut parts = text.split(':');
        let first = parts.next()?;
        let minutes: f64 = parts.next()?.parse().ok()?;
        let seconds: f64 = parts.next().map_or(Some(0.0), |s| s.parse().ok())?;
        if parts.next().is_some() {
            return None;
        }
        let (days, hours) = first.split_once('.').unwrap_or(("0", first));
        let days: f64 = days.parse().ok()?;
        let hours: f64 = hours.parse().ok()?;
        return Some(sign * (((days * 24.0 + hours) * 60.0 + minutes) * 60.0 + seconds));
    }
    let split = text.find(|c: char| c.is_ascii_alphabetic())?;
    let value: f64 = text[..split].trim().parse().ok()?;
    let unit = match &text[split..] {
        "d" | "day" | "days" => 86_400.0,
        "h" | "hour" | "hours" => 3_600.0,
        "m" | "minute" | "minutes" => 60.0,
        "s" | "second" | "seconds" => 1.0,
        _ => return None,
    };
    Some(value * unit)
}

/// A KQL timespan literal in the largest unit that keeps it whole.
fn timespan_literal(seconds: f64) -> String {
    for (unit, size) in [("d", 86_400.0), ("h", 3_600.0), ("m", 60.0)] {
        if (seconds / size).fract() == 0.0 {
            return format!("{}{unit}", seconds / size);
        }
    }
    format!("{seconds}s")
}

// ---- writing -----------------------------------------------------------------

fn with_clause(properties: Vec<(String, String)>) -> String {
    if properties.is_empty() {
        return String::new();
    }
    let list: Vec<String> = properties
        .into_iter()
        .map(|(name, value)| format!("{name} = {value}"))
        .collect();
    format!("with ({}) ", list.join(", "))
}

fn described(folder: &str, docstring: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if !folder.is_empty() {
        out.push(("folder".to_string(), string_literal(folder)));
    }
    if !docstring.is_empty() {
        out.push(("docstring".to_string(), string_literal(docstring)));
    }
    out
}

/// `.alter-merge table … column-docstrings` for the columns that have one.
pub(crate) fn column_docs_command(table: &str, columns: &[Column]) -> Option<String> {
    let docs: Vec<String> = columns
        .iter()
        .filter(|c| !c.docstring.is_empty())
        .map(|c| format!("{}:{}", entity(&c.name), string_literal(&c.docstring)))
        .collect();
    (!docs.is_empty()).then(|| {
        format!(
            ".alter-merge table {} column-docstrings ({})",
            entity(table),
            docs.join(", ")
        )
    })
}

/// The commands that create `key`, or bring an existing one to this
/// definition, in the database called `database`. All can be run again.
pub fn create_commands(key: &ObjectKey, definition: &Definition, database: &str) -> Vec<String> {
    let name = entity(&key.name);
    let one = match definition {
        Definition::Table(table) => {
            let columns: Vec<String> = table
                .columns
                .iter()
                .map(|c| format!("{}:{}", entity(&c.name), c.data_type))
                .collect();
            let mut create = format!(".create-merge table {name} ({})", columns.join(", "));
            let with = with_clause(described(&table.folder, &table.docstring));
            if !with.is_empty() {
                create.push(' ');
                create.push_str(with.trim_end());
            }
            let mut out = vec![create];
            out.extend(column_docs_command(&key.name, &table.columns));
            return out;
        }
        Definition::Mapping { json } => {
            let json = string_literal(json);
            let mapping = string_literal(&key.name);
            match &key.owner {
                Owner::ExternalTable(table) => {
                    let format = match key.format.as_str() {
                        "" => String::new(),
                        format => format!("{format} "),
                    };
                    format!(
                        ".create-or-alter external table {} {format}mapping {mapping} {json}",
                        entity(table)
                    )
                }
                owner => format!(
                    ".create-or-alter {} ingestion {} mapping {mapping} {json}",
                    owner.command(database),
                    key.format
                ),
            }
        }
        Definition::Function(function) => {
            let mut properties = described(&function.folder, &function.docstring);
            if function.view {
                properties.push(("view".to_string(), "true".to_string()));
            }
            // A function may use one that comes later, or another database.
            properties.push(("skipvalidation".to_string(), "true".to_string()));
            format!(
                ".create-or-alter function {}{name}{} {}",
                with_clause(properties),
                function.parameters,
                function.body
            )
        }
        Definition::MaterializedView(view) => {
            let mut properties = described(&view.folder, &view.docstring);
            properties.extend(view.options.iter().map(|(n, v)| (n.clone(), v.clone())));
            let source = if view.source_is_view {
                "materialized-view"
            } else {
                "table"
            };
            format!(
                ".create-or-alter materialized-view {}{name} on {source} {}\n{{\n{}\n}}",
                with_clause(properties),
                entity(&view.source),
                view.query
            )
        }
        Definition::ExternalTable { tail } => {
            format!(".create-or-alter external table {name} {tail}")
        }
        Definition::ContinuousExport { tail } => {
            format!(".create-or-alter continuous-export {name} {tail}")
        }
        Definition::Policy { merge, tail } => format!(
            ".{} {} policy {} {tail}",
            if *merge { "alter-merge" } else { "alter" },
            key.owner.command(database),
            key.name
        ),
    };
    vec![one]
}

/// The command that removes `key`.
pub fn drop_command(key: &ObjectKey, database: &str) -> String {
    let name = entity(&key.name);
    match (key.kind, &key.owner) {
        (ObjectKind::Table, _) => format!(".drop table {name} ifexists"),
        (ObjectKind::Function, _) => format!(".drop function {name} ifexists"),
        (ObjectKind::MaterializedView, _) => format!(".drop materialized-view {name} ifexists"),
        (ObjectKind::ExternalTable, _) => format!(".drop external table {name} ifexists"),
        (ObjectKind::ContinuousExport, _) => format!(".drop continuous-export {name}"),
        (ObjectKind::Mapping, Owner::ExternalTable(table)) => format!(
            ".drop external table {} mapping {}",
            entity(table),
            string_literal(&key.name)
        ),
        (ObjectKind::Mapping, owner) => format!(
            ".drop {} ingestion {} mapping {}",
            owner.command(database),
            key.format,
            string_literal(&key.name)
        ),
        // An encoding policy has no `.delete`; `Null` is the default profile.
        (ObjectKind::Policy, owner @ Owner::Column { .. }) if key.name == "encoding" => {
            format!(
                ".alter {} policy encoding type='Null'",
                owner.command(database)
            )
        }
        (ObjectKind::Policy, owner) => {
            format!(".delete {} policy {}", owner.command(database), key.name)
        }
    }
}

/// Every object, each after what it depends on: tables, their mappings,
/// external tables, then functions and views by who uses whom, then policies
/// (an update policy calls a function), then exports.
pub fn ordered(schema: &Schema) -> Vec<&ObjectKey> {
    let rank = |key: &ObjectKey| match (key.kind, &key.owner) {
        (ObjectKind::Table, _) => 0,
        (ObjectKind::Mapping, Owner::ExternalTable(_)) => 3,
        (ObjectKind::Mapping, _) => 1,
        (ObjectKind::ExternalTable, _) => 2,
        (ObjectKind::Function | ObjectKind::MaterializedView, _) => 4,
        (ObjectKind::Policy, _) => 5,
        (ObjectKind::ContinuousExport, _) => 6,
    };
    let names = schema.names();
    let mut out: Vec<&ObjectKey> = Vec::with_capacity(schema.objects.len());
    for step in 0..=6 {
        let group: Vec<&ObjectKey> = schema.objects.keys().filter(|k| rank(k) == step).collect();
        if step != 4 {
            out.extend(group);
            continue;
        }
        let mut waiting: Vec<(&ObjectKey, BTreeSet<String>)> = group
            .iter()
            .map(|key| {
                let uses = match &schema.objects[*key] {
                    Definition::Function(f) => references(&f.body, &f.parameters, &names),
                    Definition::MaterializedView(v) => {
                        let mut uses = references(&v.query, "", &names);
                        uses.views
                            .extend(v.source_is_view.then(|| v.source.clone()));
                        uses
                    }
                    _ => Names::default(),
                };
                let mut needs: BTreeSet<String> = uses.functions;
                needs.extend(uses.views);
                needs.remove(&key.name);
                (*key, needs)
            })
            .collect();
        while !waiting.is_empty() {
            let pending: BTreeSet<String> = waiting.iter().map(|(k, _)| k.name.clone()).collect();
            let (ready, blocked): (Vec<_>, Vec<_>) = waiting
                .into_iter()
                .partition(|(_, needs)| needs.is_disjoint(&pending));
            if ready.is_empty() {
                // A cycle. Functions are created unvalidated, so name order
                // is as good as any.
                out.extend(blocked.into_iter().map(|(key, _)| key));
                break;
            }
            out.extend(ready.into_iter().map(|(key, _)| key));
            waiting = blocked;
        }
    }
    out
}

/// `text` as `//` comment lines. No character in it can end the comment
/// early and turn the rest into a command.
pub(crate) fn comment(text: &str) -> String {
    let safe: String = text
        .chars()
        .map(|c| match c {
            '\n' => c,
            '\u{85}' | '\u{2028}' | '\u{2029}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let mut out = String::new();
    for line in safe.lines() {
        out.push_str("// ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub(crate) fn heading(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Table => "Tables",
        ObjectKind::Mapping => "Ingestion mappings",
        ObjectKind::ExternalTable => "External tables",
        ObjectKind::Function => "Functions",
        ObjectKind::MaterializedView => "Materialized views",
        ObjectKind::Policy => "Policies",
        ObjectKind::ContinuousExport => "Continuous exports",
    }
}

pub(crate) fn unread_line(unread: &Unread) -> String {
    let what = match (&unread.kind, &unread.name) {
        (Some(kind), Some(name)) => format!("{}: {name}", heading(*kind)),
        (Some(kind), None) => heading(*kind).to_string(),
        (None, _) => "Schema".to_string(),
    };
    let why = match &unread.reason {
        UnreadReason::Failed(message) => format!("could not be read. {}", head(message)),
        UnreadReason::Truncated => "only partly read, too many rows".to_string(),
        UnreadReason::Syntax(line) => format!("not a complete command: {line}"),
        UnreadReason::Unsupported(line) => format!("command not understood: {line}"),
        UnreadReason::OtherKind(line) => format!("not covered here: {line}"),
        UnreadReason::NotInScript => {
            "exists, but the cluster did not return its definition".to_string()
        }
    };
    format!("{what} {why}")
}

/// The opening of a script that runs as one `.execute database script`, so
/// it can be sent in one go and stops at the first error.
pub(crate) const EXECUTE: &str = ".execute database script with (ThrowOnErrors = true)\n<|\n";

/// The whole schema as one script that builds it in the database called
/// `database`.
pub fn full_script(schema: &Schema, database: &str) -> String {
    let mut out = comment(&format!("Schema of {}", schema.label));
    if !schema.is_complete() {
        out.push_str(&comment("INCOMPLETE. Not in this script:"));
        for unread in &schema.unread {
            out.push_str(&comment(&format!("  {}", unread_line(unread))));
        }
    }
    for note in &schema.notes {
        out.push_str(&comment(&format!("Not scripted: {note}")));
    }
    // The service hides an account key here, but not a shared access signature.
    let signed = |definition: &Definition| matches!(definition, Definition::ExternalTable { tail } if tail.contains("sig="));
    if schema.objects.values().any(signed) {
        out.push_str(&comment(
            "KEEP PRIVATE. The address of an external table below holds its access signature in clear text.",
        ));
    }
    // Live, or a file of this script would not compare as the same schema.
    let writes = |definition: &Definition| matches!(definition, Definition::ContinuousExport { tail } if !export_is_off(tail));
    if schema.objects.values().any(writes) {
        out.push_str(&comment(
            "WRITES FILES. The continuous exports below start to write to the storage of their external tables as soon as they exist. Leave them out where you do not want that.",
        ));
    }
    let (mut body, mut secrets) = (String::new(), String::new());
    let mut last = None;
    for key in ordered(schema) {
        let definition = &schema.objects[key];
        let commands = create_commands(key, definition, database);
        if definition.hides_a_secret() {
            for command in commands {
                secrets.push_str(&comment(&command));
                secrets.push_str("//\n");
            }
            continue;
        }
        if last != Some(key.kind) {
            body.push_str(&comment(heading(key.kind)));
            last = Some(key.kind);
        }
        for command in commands {
            body.push_str(&command);
            body.push_str("\n\n");
        }
    }
    if !body.is_empty() {
        out.push_str(EXECUTE);
        out.push_str(&body);
    }
    if !secrets.is_empty() {
        out.push_str(&comment(&format!(
            "The cluster hides these secrets as {HIDDEN_SECRET}. Fill them in, then remove the comment marks."
        )));
        out.push_str(&secrets);
    }
    if !schema.principals.is_empty() {
        out.push_str(&comment(
            "Access is not part of the schema. Review before you grant it:",
        ));
        for command in &schema.principals {
            out.push_str(&comment(command));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn schema(text: &str) -> Schema {
        let mut schema = Schema {
            label: "Source".to_string(),
            ..Schema::default()
        };
        schema.read_script(text);
        schema
    }

    const SCRIPT: &str = r#"
// tables
.create-merge table ['Raw'] (['Time']:datetime, ['Text']:System.String) with (folder = "in", docstring = 'it\'s raw')

.create table Clean (Time:datetime, Level:string)
.alter-merge table Clean column-docstrings (Level:"severity")
.create table Raw ingestion json mapping "m1"
'['
'{"column":"Time"}'
']'
.create-or-alter function with (folder='f') Parse() { Shape(Raw)

| where 1 == 1
}
.create-or-alter function Shape(T:(Time:datetime)) { T | project Time, Level='x' }
.create-or-alter materialized-view with (lookback=1d, backfill=true) Latest on table Clean { Clean | summarize arg_max(Time, *) by Level }
.alter table Clean policy update @'[{"IsEnabled":true,"Source":"Raw","Query":"Parse()"}]'
.alter database ['Old'] policy retention '{"SoftDeletePeriod":"10.00:00:00"}'
.add table Raw admins ('aaduser=x@y.z')
"#;

    #[test]
    fn reads_every_kind_of_command() {
        let s = schema(SCRIPT);
        assert_eq!(s.unread, vec![]);
        assert_eq!(s.principals.len(), 1);
        let Definition::Table(raw) = &s.objects[&ObjectKey::new(ObjectKind::Table, "Raw")] else {
            panic!("table");
        };
        assert_eq!(raw.docstring, "it's raw");
        assert_eq!(raw.columns[1].data_type, "string");
        let Definition::Table(clean) = &s.objects[&ObjectKey::new(ObjectKind::Table, "Clean")]
        else {
            panic!("table");
        };
        assert_eq!(clean.columns[1].docstring, "severity");
        let Definition::MaterializedView(view) =
            &s.objects[&ObjectKey::new(ObjectKind::MaterializedView, "Latest")]
        else {
            panic!("view");
        };
        assert_eq!(view.options.keys().collect::<Vec<_>>(), ["lookback"]);
        assert_eq!(s.objects.len(), 8);
    }

    #[test]
    fn the_script_is_ordered_and_reads_back_the_same() {
        let first = schema(SCRIPT);
        let script = full_script(&first, "New");
        let second = schema(&script);
        assert_eq!(first.objects, second.objects, "{script}");
        assert!(second.is_complete(), "{:?}", second.unread);
        let at = |text: &str| {
            script
                .find(text)
                .unwrap_or_else(|| panic!("{text} in {script}"))
        };
        assert!(at(".create-merge table ['Clean']") < at("['Shape']("));
        assert!(at("['Shape'](") < at("['Parse']("));
        assert!(at("['Parse'](") < at("policy update"));
        // The database's own policy follows the script to its new home.
        assert!(script.contains(".alter database ['New'] policy retention"));
        // Access is shown, not granted.
        assert!(script.contains("\n// .add table Raw admins"));
    }

    #[test]
    fn a_script_that_starts_exports_says_so() {
        let export = |with: &str| {
            schema(&format!(
                ".create-or-alter continuous-export E to table X {with} <| T"
            ))
        };
        let script = full_script(&export("with (intervalBetweenRuns=1h)"), "d");
        assert!(script.contains("// WRITES FILES."), "{script}");
        let script = full_script(&export("with (isDisabled=true)"), "d");
        assert!(!script.contains("WRITES FILES"), "{script}");
        assert!(script.contains("isDisabled=true"), "{script}");
    }

    #[test]
    fn hostile_names_stay_inside_their_quotes() {
        let mut s = Schema {
            label: "x\n.drop table T".to_string(),
            ..Schema::default()
        };
        s.objects.insert(
            ObjectKey::new(ObjectKind::Table, "a'] (x:int)\n.drop table T"),
            Definition::Table(TableDef {
                columns: vec![Column {
                    name: "c']".to_string(),
                    data_type: "string".to_string(),
                    docstring: String::new(),
                }],
                ..TableDef::default()
            }),
        );
        let script = full_script(&s, "d");
        assert!(
            !script.lines().any(|l| l.trim_start().starts_with(".drop")),
            "{script}"
        );
        assert_eq!(schema(&script).objects, s.objects);
    }

    #[test]
    fn a_broken_or_unknown_command_makes_the_schema_incomplete() {
        let s = schema(".create function F() { T | where x == 'a }\n.create table U (a:int)");
        assert!(!s.is_complete());
        assert!(s.may_hide(&ObjectKey::new(ObjectKind::Table, "U")));

        let s =
            schema(".create entity_group G (cluster('x').database('y'))\n.create table U (a:int)");
        assert!(!s.is_complete());
        assert!(
            s.objects
                .contains_key(&ObjectKey::new(ObjectKind::Table, "U"))
        );
        // It is no table, so it says nothing about a table that is absent.
        assert!(!s.may_hide(&ObjectKey::new(ObjectKind::Table, "V")));

        assert!(!schema("not a script").is_complete());
        assert!(schema("// only a comment\n").is_complete());
    }

    #[test]
    fn files_can_come_in_any_order_and_a_bad_one_shows() {
        let files = |last: Result<String, String>| {
            vec![
                (
                    "a.kql".to_string(),
                    Ok(".alter table T folder 'f'".to_string()),
                ),
                (
                    "b.csl".to_string(),
                    Ok(".create table T (a:int)".to_string()),
                ),
                ("c.csl".to_string(), last),
            ]
        };
        let s = Schema::from_files("x".to_string(), &files(Ok(String::new())));
        assert!(s.is_complete(), "{:?}", s.unread);
        assert!(matches!(s.objects.values().next(), Some(Definition::Table(t)) if t.folder == "f"));
        let s = Schema::from_files("x".to_string(), &files(Err("denied".to_string())));
        assert!(s.may_hide(&ObjectKey::new(ObjectKind::Function, "F")));
    }

    #[test]
    fn a_line_that_starts_with_a_dot_can_belong_to_the_query_above() {
        let (commands, problem) = split_commands(
            ".create-or-alter continuous-export E to table X <| database('d')\n.T\n.show tables",
        );
        assert_eq!(problem, None);
        assert_eq!(commands.len(), 2);
        assert!(commands[0].ends_with(".T"));
    }

    fn reads() -> DatabaseReads {
        DatabaseReads {
            script: Ok(RawTable::from_text(
                &["DatabaseSchemaScript"],
                &[&[".create-merge table ['T'] (['a']:string)"]],
            )),
            tables: Ok(RawTable::from_text(&["TableName"], &[&["T"]])),
            mappings: Ok(RawTable::from_text(
                &["Name", "Kind", "Mapping", "Database", "Table"],
                &[],
            )),
            functions: Ok(RawTable::from_text(
                &["Name", "Parameters", "Body"],
                &[&["F", "()", "{ T }"]],
            )),
            views: Ok(RawTable::from_text(
                &["Name", "SourceTable", "Query", "Lookback"],
                &[&["V", "T", "T | summarize count() by a", "1.00:00:00"]],
            )),
            external_tables: Ok(RawTable::from_text(&["TableName"], &[])),
            exports: Ok(RawTable::from_text(
                &[
                    "Name",
                    "ExternalTableName",
                    "Query",
                    "CursorScopedTables",
                    "IntervalBetweenRuns",
                    "ExportProperties",
                ],
                &[&[
                    "E",
                    "X",
                    "T",
                    r#"["['D'].['T']"]"#,
                    "01:00:00",
                    r#"{"SizeLimit":1000,"Odd":true}"#,
                ]],
            )),
        }
    }

    #[test]
    fn listings_fill_in_what_the_script_leaves_out() {
        let s = from_database("D", &reads());
        assert!(s.is_complete(), "{:?}", s.unread);
        assert_eq!(s.objects.len(), 4);
        let script = full_script(&s, "D");
        assert!(script.contains("lookback = 1d"), "{script}");
        assert!(script.contains(
            ".create-or-alter continuous-export ['E'] over (['T']) to table ['X']\nwith (intervalBetweenRuns = 1h, sizeLimit = 1000)\n<| T"
        ), "{script}");
        assert_eq!(s.notes, vec!["E: Odd = true"]);
    }

    /// Rows of `.show database ingestion mappings` from a live cluster.
    #[test]
    fn mappings_of_the_database_are_listed_not_scripted() {
        let mut reads = reads();
        reads.mappings = Ok(RawTable::from_text(
            &["Name", "Kind", "Mapping", "Database", "Table"],
            &[
                &[
                    "whole",
                    "Json",
                    r#"[{"column":"id","path":"$.id","datatype":"long"}]"#,
                    "D",
                    "",
                ],
                &["of a table", "Json", "[]", "D", "T"],
                // The column takes its value from a transform, which is gone.
                &[
                    "part",
                    "Csv",
                    r#"[{"Name":"src","DataType":"string","Ordinal":""}]"#,
                    "D",
                    "",
                ],
            ],
        ));
        let s = from_database("D", &reads);
        assert!(full_script(&s, "D").contains(
            r#".create-or-alter database ['D'] ingestion json mapping 'whole' '[{"Column":"id","Datatype":"long","Properties":{"Path":"$.id"}}]'"#
        ));
        assert_eq!(s.unread.len(), 1);
        assert_eq!(s.unread[0].name.as_deref(), Some("part"));
    }

    /// As a live cluster scripts a view over a table named `my t-1`.
    #[test]
    fn a_views_source_can_come_without_its_quotes() {
        let s = schema(
            ".create-or-alter materialized-view  ['V'] on table my t-1 { ['my t-1'] | summarize count() by a }",
        );
        assert!(s.is_complete(), "{:?}", s.unread);
        assert!(full_script(&s, "D").contains("['V'] on table ['my t-1']\n{"));
    }

    #[test]
    fn a_policy_for_several_tables_belongs_to_each() {
        let s = schema(
            ".create table A (x:int)\n.create table ['b c'] (x:int)\n.alter tables (['A'], ['b c']) policy restricted_view_access True",
        );
        assert!(s.is_complete(), "{:?}", s.unread);
        for table in ["A", "b c"] {
            let key = ObjectKey::policy(Owner::Table(table.into()), "restricted_view_access");
            assert_eq!(
                s.objects.get(&key),
                Some(&Definition::Policy {
                    merge: false,
                    tail: "True".into()
                })
            );
        }
    }

    #[test]
    fn a_disabled_view_and_a_signature_in_clear_text_are_told() {
        let mut reads = reads();
        reads.views = Ok(RawTable::from_text(
            &["Name", "SourceTable", "Query", "IsEnabled"],
            &[&["V", "T", "T | summarize count() by a", "false"]],
        ));
        let mut s = from_database("D", &reads);
        assert_eq!(s.notes[0], "V: IsEnabled = false");
        assert!(!full_script(&s, "D").contains("KEEP PRIVATE"));
        s.read_script(
            ".create external table X (a:string) kind=storage dataformat=csv (h@'https://a/b?sv=1&sig=abc')",
        );
        assert!(full_script(&s, "D").contains("// KEEP PRIVATE"));
    }

    #[test]
    fn what_could_not_be_read_is_never_taken_as_absent() {
        let mut denied = reads();
        denied.functions = Err("Forbidden".to_string());
        denied.tables = Ok(RawTable::from_text(&["TableName"], &[&["T"], &["Secret"]]));
        let s = from_database("D", &denied);
        assert!(s.may_hide(&ObjectKey::new(ObjectKind::Function, "Any")));
        assert!(s.may_hide(&ObjectKey::new(ObjectKind::Table, "Secret")));
        assert!(!s.may_hide(&ObjectKey::new(ObjectKind::Table, "Other")));
        assert!(s.may_hide(&ObjectKey::policy(
            Owner::Table("Secret".to_string()),
            "caching"
        )));
        assert!(full_script(&s, "D").contains("INCOMPLETE"));

        let mut cut = reads();
        if let Ok(table) = &mut cut.script {
            table.truncated = true;
        }
        assert!(from_database("D", &cut).may_hide(&ObjectKey::new(ObjectKind::Table, "Anything")));
    }

    #[test]
    fn hidden_secrets_are_commented_out() {
        let s = schema(
            ".create external table X (a:string) kind=storage dataformat=csv (h@'https://a/b;*****')",
        );
        let script = full_script(&s, "D");
        assert!(!script.contains(".execute"), "{script}");
        assert!(script.contains("\n// .create-or-alter external table ['X']"));
    }

    /// Lines of `.show database schema as csl script` from a live cluster.
    #[test]
    fn the_services_own_script_leaves_the_database_name_out() {
        let read = schema(
            ".alter database policy retention @'{\"SoftDeletePeriod\":\"365.00:00:00\",\"Recoverability\":\"Enabled\"}'\n\
             .alter database policy caching hotdata = time(31.00:00:00) hotindex = time(31.00:00:00)\n\
             .alter database policy encoding \"{}\"\n\
             .add database  admins (@'aaduser=00000000-0000-0000-0000-000000000000')\n",
        );
        assert!(read.is_complete(), "{:?}", read.unread);
        let named = schema(
            ".alter database ['policy'] policy retention @'{\"SoftDeletePeriod\":\"365.00:00:00\",\"Recoverability\":\"Enabled\"}'",
        );
        assert!(named.is_complete(), "{:?}", named.unread);
        let retention = named.objects.iter().next().unwrap();
        assert_eq!(read.objects.get(retention.0), Some(retention.1));
        assert_eq!(read.objects.len(), 3);
    }

    #[test]
    fn timespans() {
        assert_eq!(timespan_seconds("365.00:00:00"), Some(31_536_000.0));
        assert_eq!(timespan_seconds("00:05:00"), Some(300.0));
        assert_eq!(timespan_seconds("10d"), Some(864_000.0));
        assert_eq!(timespan_seconds("soon"), None);
        assert_eq!(timespan_literal(5_400.0), "90m");
    }
}
